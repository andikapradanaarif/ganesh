//! Small process and HTTP utilities shared by the benchmark runners. Kept
//! dependency-free and deliberately boring: sibling-binary resolution, a
//! readiness-checked server child, REST helpers, citation verification and
//! RSS measurement. No benchmark scoring or retrieval logic lives here.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub(crate) fn sibling_binary(name: &str) -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    let first = exe.parent().unwrap().join(name);
    // Unit-test executables can live under target/<profile>/build/<pkg>/out
    // rather than beside the workspace binaries. Walk ancestors until the
    // profile directory (or the normal binary directory) is found. This is
    // still sibling-binary execution — never cargo and never PATH lookup.
    // Never walk arbitrary ancestors up to `/`: a stale binary outside the
    // Cargo target tree must not silently replace the binary built with this
    // bench executable. Inside target/<profile>/build/... the legitimate
    // sibling is target/<profile>/<name>; stop at the target boundary.
    let in_cargo_target = exe.components().any(|c| c.as_os_str() == "target");
    for dir in exe.ancestors().skip(1) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return candidate;
        }
        if !in_cargo_target || dir.file_name().is_some_and(|n| n == "target") {
            break;
        }
    }
    first
}

pub(crate) fn run_command_json(cmdline: &str, payload: &Value) -> Result<String, String> {
    let mut parts = cmdline.split_whitespace();
    let program = parts.next().ok_or_else(|| "empty command".to_string())?;
    let mut child = Command::new(program)
        .args(parts)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn {program}: {e}"))?;

    // Write stdin and drain both output pipes concurrently. Writing all input
    // before draining output can deadlock once either pipe buffer fills.
    let input = payload.to_string();
    let mut stdin = child.stdin.take().ok_or("missing stdin pipe")?;
    std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let mut stdout_pipe = child.stdout.take().ok_or("missing stdout pipe")?;
    let mut stderr_pipe = child.stderr.take().ok_or("missing stderr pipe")?;
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut v = Vec::new();
        let r = stdout_pipe.read_to_end(&mut v).map(|_| v);
        let _ = out_tx.send(r);
    });
    std::thread::spawn(move || {
        let mut v = Vec::new();
        let r = stderr_pipe.read_to_end(&mut v).map(|_| v);
        let _ = err_tx.send(r);
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait().map_err(|e| format!("wait {program}: {e}"))? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("command timed out after 30s and was killed".to_string());
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let stdout = out_rx.recv_timeout(Duration::from_secs(2)).map_err(|e| format!("drain stdout: {e}"))?.map_err(|e| format!("read stdout: {e}"))?;
    let stderr = err_rx.recv_timeout(Duration::from_secs(2)).map_err(|e| format!("drain stderr: {e}"))?.map_err(|e| format!("read stderr: {e}"))?;
    if !status.success() {
        let detail: String = String::from_utf8_lossy(&stderr).chars().take(300).collect();
        return Err(format!("command exited with {}: {}", status, detail.trim()));
    }
    Ok(String::from_utf8_lossy(&stdout).to_string())
}


pub(crate) struct Server {
    pub(crate) child: Child,
    pub(crate) rest: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) fn spawn_server(db: &std::path::Path, policy: &std::path::Path) -> Server {
    let mut cmd = Command::new(sibling_binary(mem_brand::SERVER_BIN));
    // The server resolves fixture model directories relative to its cwd.
    // Cargo unit tests run with crate-local cwds, while the documented bench
    // contract is workspace-root-relative; make spawned servers follow the
    // workspace-root contract whenever this checkout is available.
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent());
    if let Some(root) = workspace.filter(|p| p.join("Cargo.toml").exists()) {
        cmd.current_dir(root);
    }
    let mut child = cmd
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
    // Keep draining stdout for the server's lifetime: dropping the pipe can
    // turn a later server log write into EPIPE/SIGPIPE mid-benchmark.
    std::thread::spawn(move || {
        let mut sink = String::new();
        loop {
            sink.clear();
            match stdout.read_line(&mut sink) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    Server { child, rest: format!("http://{addr}") }
}

pub(crate) fn rss_kb(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .or_else(|_| -> Result<String, std::io::Error> {
            let out = Command::new("ps").args(["-o", "rss=", "-p", &pid.to_string()]).output()?;
            Ok(String::from_utf8_lossy(&out.stdout).to_string())
        })
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS"))
                .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
                .or_else(|| s.trim().parse().ok())
        })
        .unwrap_or(0)
}

pub(crate) static HTTP: LazyLock<ureq::Agent> = LazyLock::new(ureq::Agent::new);

/// Consolidated-store cache identity shared by every benchmark harness. The
/// write-semantics version is bumped whenever durable fact writes change
/// meaning so stale consolidated caches can never masquerade as fresh
/// end-to-end runs; v7 covers revoke-safe tag indexing, conflict-resolution
/// reconfirmation boundaries, mixed-semantics duplicate boundaries and
/// legacy tag-provenance backfill.
pub(crate) const FACTS_EXTRACTOR_PROMPT_VERSION: &str = "v3";
pub(crate) const CONSOLIDATED_CACHE_WRITE_VERSION: &str = "m36b-write-v7";

/// Retrieval-response validity shared by both harnesses: the response status
/// must be a legitimate retrieval outcome AND every citation it surfaced must
/// have been verified through the real citation endpoint. A failed citation
/// open is never a valid reader input — it propagates into instrumentation
/// error accounting instead of silently passing as evidence.
/// Citation-integrity verdict for one retrieval response. `evidence_items`
/// counts reader-visible evidence rows (passages, facts, profile items,
/// brief entries); `references_*` count individual citation token opens;
/// `invalid_items` counts integrity failures: missing/empty/malformed
/// citation arrays, empty tokens, failed opens and identity mismatches.
/// A response is valid only when nothing was invalid AND every reference
/// resolved — an empty-but-legitimate abstention (0 items, 0 references) is
/// valid, while any broken or missing citation is not.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct EvidenceVerification {
    pub evidence_items: usize,
    pub references_checked: usize,
    pub references_verified: usize,
    pub invalid_items: usize,
}

impl EvidenceVerification {
    pub(crate) fn is_valid(&self) -> bool {
        self.invalid_items == 0 && self.references_checked == self.references_verified
    }
}

pub(crate) fn retrieval_valid(status: &str, verif: &EvidenceVerification) -> bool {
    matches!(status, "ok" | "insufficient_context" | "conflicting_evidence") && verif.is_valid()
}

/// Only the connection pool spans questions. Bind response reuse to one
/// read phase, server and credential, including failures for that phase.
pub(crate) struct CitationCache<'a> {
    rest: &'a str,
    key: &'a str,
    opened: std::collections::HashMap<String, Option<Value>>,
    unique: &'a std::cell::Cell<usize>,
}

impl<'a> CitationCache<'a> {
    pub fn new(rest: &'a str, key: &'a str, unique: &'a std::cell::Cell<usize>) -> Self {
        Self { rest, key, unique, opened: Default::default() }
    }

    fn open(&mut self, token: &str) -> Option<&Value> {
        self.opened.entry(token.to_string()).or_insert_with(|| {
            self.unique.set(self.unique.get() + 1);
            HTTP.get(&format!("{}/v1/citations/{token}", self.rest)).set(mem_brand::AUTH_HEADER, self.key)
                .call().ok()?.into_json().ok()
        }).as_ref()
    }
}

pub(crate) fn post_json(rest: &str, key: &str, path: &str, body: Value) -> Result<Value, String> {
    match HTTP.post(&format!("{rest}{path}")).set(mem_brand::AUTH_HEADER, key).send_json(body) {
        Ok(resp) => resp.into_json::<Value>().map_err(|e| format!("decode {path}: {e}")),
        Err(ureq::Error::Status(code, resp)) => {
            let v = resp.into_json::<Value>().unwrap_or(json!({}));
            Err(format!("http {code} {path}: {}", v["error"].as_str().unwrap_or("")))
        }
        Err(e) => Err(format!("transport {path}: {e}")),
    }
}

/// Mode-2 aware soft search: when the benchmark runs `--search-mode
/// adaptive` the request carries the ladder opt-in and execution trace, and
/// an optional tier cap — legacy callers pass `false`/`None` and produce the
/// byte-identical historical request shape.
/// U3: the honest Mode-1 retrieval width — the server's execution width is
/// always `top_k.clamp(1, 24)`, so a request above 24 silently narrows at
/// the server and a report claiming width 40 would be fiction. Both arms
/// request AND report this exact effective width.
pub(crate) fn mode1_effective_top_k(requested: usize) -> usize {
    requested.max(10).clamp(1, 24)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn search_soft_m2(rest: &str, key: &str, question: &str, top_k: usize, as_of: Option<&str>, include_abstained: bool, adaptive: bool, max_tier: Option<&str>) -> Value {
    let mut body = json!({"query": question, "key": key, "top_k": top_k, "include_abstained_passages": include_abstained});
    if let Some(a) = as_of.filter(|s| !s.is_empty()) {
        body["as_of"] = json!(a);
    }
    if adaptive {
        body["adaptive"] = json!(true);
        body["include_execution_trace"] = json!(true);
        if let Some(t) = max_tier {
            body["max_tier"] = json!(t);
        }
    }
    post_json(rest, key, "/v1/search", body).unwrap_or(json!({"status": "error"}))
}

/// Benchmark INCOMPLETE convention: instrumentation failure means the run may
/// look cleaner than it really was, so it can never exit as a measured success.
pub(crate) fn instrumented_exit_code(instrument_errors: usize) -> i32 {
    if instrument_errors > 0 { 3 } else { 0 }
}

pub(crate) fn brief(rest: &str, key: &str, project: &str, as_of: Option<&str>) -> Result<Value, String> {
    let mut body = json!({"project": project});
    if let Some(a) = as_of.filter(|s| !s.is_empty()) {
        body["as_of"] = json!(a);
    }
    post_json(rest, key, "/v1/brief", body)
}

/// Open every citation surfaced in a compact brief (checkpoints and lessons)
/// through REST. Count every reference but open each token once. Unlike search hits
/// there is no passage identity in the brief entry to compare against, so a
/// permission-checked successful open is the integrity signal here.
pub(crate) fn verify_brief_citations(cache: &mut CitationCache<'_>, brief: &Value) -> EvidenceVerification {
    let mut v = EvidenceVerification::default();
    for section in ["checkpoints", "lessons"] {
        for row in brief[section].as_array().cloned().unwrap_or_default() {
            v.evidence_items += 1;
            match row["citation"].as_str().filter(|t| !t.is_empty()) {
                None => v.invalid_items += 1,
                Some(tok) => {
                    v.references_checked += 1;
                    if cache.open(tok).is_some() {
                        v.references_verified += 1;
                    } else {
                        v.invalid_items += 1;
                    }
                }
            }
        }
    }
    v
}

/// Open every citation in a search response through REST and require the
/// opened passage identity to match the returned passage identity. HTTP 200
/// alone is not integrity: a token resolving to a different revision is still
/// a failure. Returns (checked, ok).
pub(crate) fn facts_search(rest: &str, key: &str, question: &str, top_k: usize, as_of: Option<&str>) -> Value {
    let mut body = json!({"query": question, "top_k": top_k});
    if let Some(a) = as_of.filter(|s| !s.is_empty()) {
        body["as_of"] = json!(a);
    }
    post_json(rest, key, "/v1/facts/search", body).unwrap_or(json!({"status": "error", "facts": []}))
}

pub(crate) fn facts_profile(rest: &str, key: &str, question: &str, as_of: Option<&str>, max_facts_per_entity: usize) -> Value {
    let mut body = json!({"query": question, "max_facts_per_entity": max_facts_per_entity});
    if let Some(a) = as_of.filter(|s| !s.is_empty()) {
        body["as_of"] = json!(a);
    }
    post_json(rest, key, "/v1/facts/profile", body).unwrap_or(json!({"status": "error", "entity_profiles": []}))
}

/// Core-packed profile fetch (M4-A): the server applies the relevance floor,
/// fact deduplication, evidence-gap gating and whole-item token budgeting —
/// the bench measures and forwards, never re-implements.
/// Inputs the bench forwards to the server-side packer: the whole-item
/// token budget plus the exact subtractive exclusion sets the reader already
/// retrieved. Grouped so the forwarder stays a thin, arity-clean adapter.
pub(crate) struct ProfilePackCall<'a> {
    pub token_budget: usize,
    pub exclude_fact_ids: &'a [String],
    pub exclude_citations: &'a [String],
}

pub(crate) fn facts_profile_packed(
    rest: &str,
    key: &str,
    question: &str,
    as_of: Option<&str>,
    max_facts_per_entity: usize,
    call: &ProfilePackCall<'_>,
) -> Value {
    let mut body = json!({
        "query": question,
        "max_facts_per_entity": max_facts_per_entity,
        "token_budget": call.token_budget,
        "intent_gate": true,
        "evidence_gap_only": true,
        "exclude_fact_ids": call.exclude_fact_ids,
        "exclude_citations": call.exclude_citations,
    });
    if let Some(a) = as_of.filter(|s| !s.is_empty()) {
        body["as_of"] = json!(a);
    }
    post_json(rest, key, "/v1/facts/profile", body).unwrap_or(json!({"status": "error", "entity_profiles": []}))
}

/// Project a core-packed profile response into the exact reader attachment
/// item shape the legacy compactor produced — same keys, same grouping, no
/// relevance_rank and no fact_id — so core/legacy reader payloads differ
/// only in content selection, never in schema noise. The endpoint already
/// applied whole-item budgeting, citation-preserving ordering and
/// display-name disambiguation; this is a pure projection.
pub(crate) fn format_packed_profiles(response: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for profile in response["entity_profiles"].as_array().cloned().unwrap_or_default() {
        let mut categories = Vec::new();
        for category in profile["categories"].as_array().cloned().unwrap_or_default() {
            let items = category["items"].as_array().cloned().unwrap_or_default().iter().map(|item| {
                json!({
                    "subject": item["subject"].as_str().unwrap_or(""),
                    "predicate": item["predicate"].as_str().unwrap_or(""),
                    "object": item["object"].as_str().unwrap_or(""),
                    "valid_from": item["valid_from"].as_str().unwrap_or(""),
                    "asserted_at": item["asserted_at"].as_str().unwrap_or(""),
                    "tags": item["tags"].as_array().cloned().unwrap_or_default(),
                    "citations": item["citations"].as_array().cloned().unwrap_or_default(),
                })
            }).collect::<Vec<_>>();
            categories.push(json!({"name": category["name"].as_str().unwrap_or(""), "items": items}));
        }
        out.push(json!({
            "entity": profile["entity"].as_str().unwrap_or(""),
            "entity_id": profile["entity_id"].as_str().unwrap_or(""),
            "categories": categories,
        }));
    }
    out
}

/// Verify the citation array of one fact or profile item: it must be a
/// non-empty array of non-empty string tokens that all resolve through the
/// shared cache. Any missing, empty or malformed array — or any failed or
/// unverifiable open — invalidates the item.
fn verify_item_citations(cache: &mut CitationCache<'_>, item: &Value, v: &mut EvidenceVerification) {
    v.evidence_items += 1;
    let Some(tokens) = item["citations"].as_array().filter(|a| !a.is_empty()) else {
        v.invalid_items += 1;
        return;
    };
    for token in tokens {
        match token.as_str().filter(|t| !t.is_empty()) {
            None => v.invalid_items += 1,
            Some(tok) => {
                v.references_checked += 1;
                if cache.open(tok).is_some() {
                    v.references_verified += 1;
                } else {
                    v.invalid_items += 1;
                }
            }
        }
    }
}

pub(crate) fn verify_profile_citations(cache: &mut CitationCache<'_>, response: &Value) -> EvidenceVerification {
    let mut v = EvidenceVerification::default();
    for profile in response["entity_profiles"].as_array().cloned().unwrap_or_default() {
        for category in profile["categories"].as_array().cloned().unwrap_or_default() {
            for item in category["items"].as_array().cloned().unwrap_or_default() {
                verify_item_citations(cache, &item, &mut v);
            }
        }
    }
    v
}


/// Reader-visible entity profile compaction budget, shared by payload
/// construction and post-compaction instrumentation so both measure the
/// exact same bytes. 2400 keeps profiles a cross-session supplement instead
/// of letting them dominate the reader context window and dilute passages.
pub(crate) const PROFILE_COMPACTION_BUDGET: usize = 2400;

/// Count items in an endpoint (uncompacted) entity-profiles response.
pub(crate) fn endpoint_profile_items(response: &Value) -> usize {
    response["entity_profiles"].as_array().cloned().unwrap_or_default()
        .iter()
        .flat_map(|p| p["categories"].as_array().cloned().unwrap_or_default())
        .map(|c| c["items"].as_array().map(|i| i.len()).unwrap_or(0))
        .sum()
}

/// Count items in a compacted profile vector (the exact reader-visible shape).
pub(crate) fn compacted_profile_items(compacted: &[Value]) -> usize {
    compacted
        .iter()
        .flat_map(|p| p["categories"].as_array().cloned().unwrap_or_default())
        .map(|c| c["items"].as_array().map(|i| i.len()).unwrap_or(0))
        .sum()
}

/// Verify citations of the compacted reader-visible profile items. This is
/// deliberately separate from endpoint verification: a citation that survives
/// compaction must resolve through the real citation endpoint exactly like a
/// passage citation.
pub(crate) fn verify_compacted_profile_citations(cache: &mut CitationCache<'_>, compacted: &[Value]) -> EvidenceVerification {
    let mut v = EvidenceVerification::default();
    for profile in compacted {
        for category in profile["categories"].as_array().cloned().unwrap_or_default() {
            for item in category["items"].as_array().cloned().unwrap_or_default() {
                verify_item_citations(cache, &item, &mut v);
            }
        }
    }
    v
}

/// Accumulator for post-compaction profile instrumentation across one benchmark run.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProfileCompactionTotals {
    pub nonempty_queries: u64,
    pub emptied_by_facts_dedup: u64,
    pub dropped_by_compaction: u64,
    pub items_total: u64,
    pub bytes: Vec<f64>,
    pub citations_checked: u64,
    pub citations_ok: u64,
    // M4-A core-mode additive counters, accumulated verbatim from the
    // endpoint's packing summaries. Legacy mode never writes these.
    #[serde(default)]
    pub core_gated_out_no_evidence_gap: u64,
    #[serde(default)]
    pub core_gated_out_intent: u64,
    #[serde(default)]
    pub core_attached: u64,
    #[serde(default)]
    pub core_dropped_by_relevance: u64,
    #[serde(default)]
    pub core_dropped_by_passage_overlap: u64,
    #[serde(default)]
    pub core_dropped_by_budget: u64,
    #[serde(default)]
    pub core_net_new_items_total: u64,
    #[serde(default)]
    pub core_dropped_by_duplicate_fact: u64,
    #[serde(default)]
    pub core_dropped_by_entity_cap: u64,
    #[serde(default)]
    pub core_tokens: Vec<f64>,
    /// Reader-visible token measurements (`estimate_tokens` over the exact
    /// serialized compacted profiles the reader payload carried) in BOTH
    /// packing modes — the apples-to-apples companion to the endpoint wire
    /// estimate, which additionally prices `fact_id` and `relevance_rank`.
    #[serde(default)]
    pub reader_tokens: Vec<f64>,
}

impl ProfileCompactionTotals {
    pub(crate) fn merge(&mut self, other: &Self) {
        self.nonempty_queries += other.nonempty_queries;
        self.emptied_by_facts_dedup += other.emptied_by_facts_dedup;
        self.dropped_by_compaction += other.dropped_by_compaction;
        self.items_total += other.items_total;
        self.bytes.extend_from_slice(&other.bytes);
        self.citations_checked += other.citations_checked;
        self.citations_ok += other.citations_ok;
        self.core_gated_out_no_evidence_gap += other.core_gated_out_no_evidence_gap;
        self.core_gated_out_intent += other.core_gated_out_intent;
        self.core_attached += other.core_attached;
        self.core_dropped_by_relevance += other.core_dropped_by_relevance;
        self.core_dropped_by_passage_overlap += other.core_dropped_by_passage_overlap;
        self.core_dropped_by_budget += other.core_dropped_by_budget;
        self.core_net_new_items_total += other.core_net_new_items_total;
        self.core_dropped_by_duplicate_fact += other.core_dropped_by_duplicate_fact;
        self.core_dropped_by_entity_cap += other.core_dropped_by_entity_cap;
        self.core_tokens.extend_from_slice(&other.core_tokens);
        self.reader_tokens.extend_from_slice(&other.reader_tokens);
    }

    /// Accumulate one core-mode endpoint packing summary verbatim — the
    /// server owns the packing decision, the bench only counts it.
    pub(crate) fn record_core_packing(&mut self, endpoint_response: &Value) {
        let packing = &endpoint_response["packing"];
        if packing.is_null() {
            return;
        }
        match packing["gate_decision"].as_str().unwrap_or("") {
            "gated_out_no_evidence_gap" => self.core_gated_out_no_evidence_gap += 1,
            "gated_out_intent" => self.core_gated_out_intent += 1,
            "attached" => {
                self.core_attached += 1;
                self.core_tokens.push(packing["estimated_tokens"].as_f64().unwrap_or(0.0));
            }
            _ => {}
        }
        self.core_dropped_by_relevance += packing["dropped_by_relevance"].as_u64().unwrap_or(0);
        self.core_dropped_by_passage_overlap += packing["dropped_by_passage_overlap"].as_u64().unwrap_or(0);
        self.core_dropped_by_budget += packing["dropped_by_budget"].as_u64().unwrap_or(0);
        self.core_dropped_by_duplicate_fact += packing["dropped_by_duplicate_fact"].as_u64().unwrap_or(0);
        self.core_dropped_by_entity_cap += packing["dropped_by_entity_cap"].as_u64().unwrap_or(0);
        self.core_net_new_items_total += packing["net_new_items_kept"].as_u64().unwrap_or(0);
    }
    /// Measure one query from the exact compacted vector embedded in the
    /// reader payload. The callsite compacts ONCE per question and reuses the
    /// output for both instrumentation and the payload, so the bytes measured
    /// here are byte-identical to what the reader saw by construction.
    pub(crate) fn record_compacted(&mut self, cache: &mut CitationCache<'_>, endpoint_response: &Value, result: &Compaction) {
        let compacted = &result.profiles;
        let endpoint_items = endpoint_profile_items(endpoint_response);
        if endpoint_items == 0 {
            return;
        }
        let compacted_items = compacted_profile_items(compacted);
        if result.emptied_by_dedup {
            self.emptied_by_facts_dedup += 1;
        } else if compacted_items == 0 {
            self.dropped_by_compaction += 1;
        } else {
            self.nonempty_queries += 1;
        }
        self.items_total += compacted_items as u64;
        let serialized = serde_json::to_string(compacted).unwrap_or_default();
        self.bytes.push(serialized.len() as f64);
        if compacted_items > 0 {
            // Apples-to-apples reader-visible token measurement — the exact
            // JSON the reader payload carried, in BOTH packing modes.
            self.reader_tokens.push(mem_core::facts::pack::estimate_tokens(&serialized) as f64);
        }
        let verif = verify_compacted_profile_citations(cache, compacted);
        self.citations_checked += verif.references_checked as u64;
        self.citations_ok += verif.references_verified as u64;
    }

    pub(crate) fn json(&self) -> Value {
        let mut bytes = self.bytes.clone();
        bytes.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mean = bytes.iter().sum::<f64>() / bytes.len().max(1) as f64;
        let p50 = bytes.get(bytes.len() / 2).copied().unwrap_or(0.0);
        let max = bytes.last().copied().unwrap_or(0.0);
        let mut core_tokens = self.core_tokens.clone();
        core_tokens.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let ct_mean = core_tokens.iter().sum::<f64>() / core_tokens.len().max(1) as f64;
        let ct_p50 = core_tokens.get(core_tokens.len() / 2).copied().unwrap_or(0.0);
        let ct_max = core_tokens.last().copied().unwrap_or(0.0);
        let mut reader_tokens = self.reader_tokens.clone();
        reader_tokens.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let rt_mean = reader_tokens.iter().sum::<f64>() / reader_tokens.len().max(1) as f64;
        let rt_p50 = reader_tokens.get(reader_tokens.len() / 2).copied().unwrap_or(0.0);
        let rt_max = reader_tokens.last().copied().unwrap_or(0.0);
        json!({
            "profiles_nonempty_queries": self.nonempty_queries,
            "profiles_emptied_by_facts_dedup": self.emptied_by_facts_dedup,
            "profiles_dropped_by_compaction": self.dropped_by_compaction,
            "compacted_profile_items_total": self.items_total,
            "compacted_profile_bytes_mean": mean,
            "compacted_profile_bytes_p50": p50,
            "compacted_profile_bytes_max": max,
            "post_compaction_profile_citations_checked": self.citations_checked,
            "post_compaction_profile_citations_ok": self.citations_ok,
            "core_profiles_attached": self.core_attached,
            "core_profiles_gated_out_no_evidence_gap": self.core_gated_out_no_evidence_gap,
            "core_profiles_gated_out_intent": self.core_gated_out_intent,
            "core_dropped_by_relevance": self.core_dropped_by_relevance,
            "core_dropped_by_passage_overlap": self.core_dropped_by_passage_overlap,
            "core_dropped_by_budget": self.core_dropped_by_budget,
            "core_net_new_items_total": self.core_net_new_items_total,
            "core_dropped_by_duplicate_fact": self.core_dropped_by_duplicate_fact,
            "core_dropped_by_entity_cap": self.core_dropped_by_entity_cap,
            "endpoint_profile_tokens_mean": ct_mean,
            "endpoint_profile_tokens_p50": ct_p50,
            "endpoint_profile_tokens_max": ct_max,
            "reader_profile_tokens_mean": rt_mean,
            "reader_profile_tokens_p50": rt_p50,
            "reader_profile_tokens_max": rt_max,
        })
    }
}

pub(crate) fn artifact_provenance() -> Value {
    let git = |args: &[&str]| {
        Command::new("git").args(args).output().ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default()
    };
    let digest = |name: &str| {
        let path = sibling_binary(name);
        std::fs::read(&path).map(|bytes| mem_core::citation::sha256_hex(&bytes)).unwrap_or_default()
    };
    json!({
        "git_head": git(&["rev-parse", "HEAD"]),
        "git_dirty": !git(&["status", "--porcelain"]).is_empty(),
        "bench_binary_sha256": std::env::current_exe().ok().and_then(|p| std::fs::read(p).ok()).map(|b| mem_core::citation::sha256_hex(&b)).unwrap_or_default(),
        "server_binary_sha256": digest(mem_brand::SERVER_BIN),
        "mcp_binary_sha256": digest(mem_brand::MCP_BIN),
        "capture_binary_sha256": digest(mem_brand::CAPTURE_BIN),
    })
}

pub(crate) struct Compaction {
    pub profiles: Vec<Value>,
    pub emptied_by_dedup: bool,
}

fn same_fact(a: &Value, b: &Value) -> bool {
    let field = |v: &Value, key: &str| norm_text(v[key].as_str().unwrap_or_default());
    let id = |v: &Value| v["fact_id"].as_str().is_some_and(|s| !s.is_empty());
    if id(a) && id(b) { return a["fact_id"] == b["fact_id"]; }
    let object = |v: &Value| match v["object_entity_id"].as_str().filter(|s| !s.is_empty()) {
        Some(id) => (true, id.to_owned()),
        None => (false, field(v, "object")),
    };
    a["valid_from"] == b["valid_from"] && field(a, "subject") == field(b, "subject")
        && field(a, "predicate") == field(b, "predicate") && object(a) == object(b)
}

/// Compact profiles for the reader without inventing or copying evidence. The
/// endpoint order is already query-prioritized; this greedy deterministic
/// projection keeps whole structured entries within an approximate character
/// budget and preserves citation tokens for auditability. Items duplicating a
/// fact already present in the reader's facts array are dropped so the
/// profile carries strictly net-new cross-session evidence.
pub(crate) fn compact_entity_profiles(response: &Value, budget: usize, facts_response: Option<&Value>) -> Compaction {
    #[derive(Clone)]
    struct Candidate {
        entity: String,
        entity_id: String,
        category: String,
        relevance_rank: usize,
        sequence: usize,
        value: Value,
    }

    let facts = facts_response.and_then(|fr| fr["facts"].as_array()).map(Vec::as_slice).unwrap_or_default();
    let mut deduped = false;
    let mut candidates = Vec::new();
    let mut sequence = 0usize;
    for profile in response["entity_profiles"].as_array().cloned().unwrap_or_default().into_iter() {
        let entity = profile["entity"].as_str().unwrap_or("").to_string();
        // Project-local identity is the grouping key: two projects may carry
        // different entities with identical display names, and merging them
        // would silently cross-attribute memories. Legacy responses without
        // entity_id fall back to the display name.
        let entity_id = profile["entity_id"].as_str().filter(|s| !s.is_empty()).unwrap_or(&entity).to_string();
        for category in profile["categories"].as_array().cloned().unwrap_or_default().into_iter() {
            let cat = category["name"].as_str().unwrap_or("").to_string();
            for item in category["items"].as_array().cloned().unwrap_or_default() {
                if facts.iter().any(|fact| same_fact(fact, &item)) {
                    deduped = true;
                    continue;
                }
                // relevance_rank stays internal to selection ordering; it is
                // benchmark scaffolding, not evidence, and is never shown to
                // the reader.
                let compact = json!({
                    "subject": item["subject"].as_str().unwrap_or(""),
                    "predicate": item["predicate"].as_str().unwrap_or(""),
                    "object": item["object"].as_str().unwrap_or(""),
                    "valid_from": item["valid_from"].as_str().unwrap_or(""),
                    "asserted_at": item["asserted_at"].as_str().unwrap_or(""),
                    "tags": item["tags"].as_array().cloned().unwrap_or_default(),
                    "citations": item["citations"].as_array().cloned().unwrap_or_default(),
                });
                candidates.push(Candidate {
                    entity: entity.clone(),
                    entity_id: entity_id.clone(),
                    category: cat.clone(),
                    relevance_rank: item["relevance_rank"].as_u64().filter(|&r| r > 0).unwrap_or(usize::MAX as u64) as usize,
                    sequence,
                    value: compact,
                });
                sequence += 1;
            }
        }
    }
    // Select globally by query relevance, not chronology. The endpoint already
    // assigns rank before category regrouping; rank zero/absent is legacy data
    // and falls behind explicitly ranked current responses.
    candidates.sort_by(|a, b| {
        a.relevance_rank.cmp(&b.relevance_rank)
            .then(a.sequence.cmp(&b.sequence))
    });

    fn render(selected: &[Candidate]) -> Vec<Value> {
        // Display-name collision detection: distinct project-local entity ids
        // sharing one display name get an id-disambiguated label so the reader
        // never merges two different people or places.
        let mut name_counts = std::collections::HashMap::<String, std::collections::HashSet<String>>::new();
        for item in selected {
            name_counts.entry(item.entity.clone()).or_default().insert(item.entity_id.clone());
        }
        let display_for = |entity: &str, entity_id: &str| -> String {
            if name_counts.get(entity).is_some_and(|ids| ids.len() > 1) {
                format!("{entity} [{entity_id}]")
            } else {
                entity.to_string()
            }
        };
        let mut out = Vec::<Value>::new();
        let mut entity_positions = std::collections::HashMap::<String, usize>::new();
        for item in selected {
            let entity_pos = match entity_positions.get(&item.entity_id) {
                Some(pos) => *pos,
                None => {
                    out.push(json!({"entity": display_for(&item.entity, &item.entity_id), "entity_id": item.entity_id, "categories": []}));
                    entity_positions.insert(item.entity_id.clone(), out.len() - 1);
                    out.len() - 1
                }
            };
            let categories = out[entity_pos]["categories"].as_array_mut().expect("categories array");
            let cat_pos = categories.iter().position(|c| c["name"].as_str().unwrap_or("") == item.category);
            let cat_pos = match cat_pos {
                Some(pos) => pos,
                None => {
                    categories.push(json!({"name": item.category, "items": []}));
                    categories.len() - 1
                }
            };
            categories[cat_pos]["items"].as_array_mut().expect("items array").push(item.value.clone());
        }
        // Presentation remains chronological inside each category; selection was
        // already global-rank based, so reordering whole immutable items cannot
        // truncate citations or alter the selection contract.
        for profile in &mut out {
            if let Some(categories) = profile["categories"].as_array_mut() {
                categories.sort_by(|a, b| a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or("")));
                for category in categories {
                    if let Some(items) = category["items"].as_array_mut() {
                        items.sort_by(|a, b| a["valid_from"].as_str().unwrap_or("").cmp(b["valid_from"].as_str().unwrap_or("")));
                    }
                }
            }
        }
        out
    }

    let emptied_by_dedup = deduped && candidates.is_empty();
    let mut selected: Vec<Candidate> = Vec::new();
    let mut current_len = serde_json::to_string(&render(&selected)).map(|s| s.len()).unwrap_or(0);
    for candidate in candidates {
        // Fast skip: envelope overhead only ever ADDS bytes, so when the item
        // alone cannot fit in the remaining budget it can never be selected —
        // no need to re-render the whole trial vector.
        let item_len = serde_json::to_string(&candidate.value).map(|s| s.len()).unwrap_or(usize::MAX);
        if current_len + item_len > budget {
            continue;
        }
        let mut trial = selected.clone();
        trial.push(candidate);
        // Whole-item transactional fitting: if this item's complete JSON plus
        // its entity/category envelopes crosses the hard byte bound, it is not
        // selected at all. Lower-rank items are still tried afterward, and an
        // already selected item is never evicted by a later envelope surprise.
        let trial_len = serde_json::to_string(&render(&trial)).map(|s| s.len()).unwrap_or(usize::MAX);
        if trial_len <= budget {
            selected = trial;
            current_len = trial_len;
        }
    }
    Compaction { profiles: render(&selected), emptied_by_dedup }
}

pub(crate) fn verify_fact_citations(cache: &mut CitationCache<'_>, response: &Value) -> EvidenceVerification {
    let mut v = EvidenceVerification::default();
    for f in response["facts"].as_array().cloned().unwrap_or_default() {
        verify_item_citations(cache, &f, &mut v);
    }
    v
}

pub(crate) fn verify_citations(cache: &mut CitationCache<'_>, response: &Value) -> EvidenceVerification {
    let mut v = EvidenceVerification::default();
    for p in response["passages"].as_array().cloned().unwrap_or_default() {
        v.evidence_items += 1;
        let token = p["citation"].as_str().unwrap_or("");
        if token.is_empty() {
            v.invalid_items += 1;
            continue;
        }
        v.references_checked += 1;
        match cache.open(token) {
            Some(opened)
                if opened["passage_id"].as_str() == p["passage_id"].as_str()
                    && opened["revision"].as_str() == p["revision"].as_str() =>
            {
                v.references_verified += 1;
            }
            // A token resolving to a DIFFERENT passage identity is an
            // integrity failure, not just a miss.
            _ => v.invalid_items += 1,
        }
    }
    v
}

/// Mode-1's historical spot check: first returned citation, HTTP success only.
/// Kept separate so the existing zero-provider reports remain bit-identical.
pub(crate) fn verify_first_citation_mode1(rest: &str, key: &str, response: &Value) -> (usize, usize) {
    let Some(tok) = response["passages"].as_array().and_then(|a| a.first()).and_then(|p| p["citation"].as_str()) else {
        return (0, 0);
    };
    let ok = HTTP.get(&format!("{rest}/v1/citations/{tok}")).set(mem_brand::AUTH_HEADER, key).call().is_ok() as usize;
    (1, ok)
}

/// Resolve one citation token through REST: true iff the immutable ledger
/// serves it for this credential.
/// Whitespace/case normalization used by deterministic offline scorers.
pub(crate) fn norm_text(t: &str) -> String {
    t.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}


pub(crate) fn validate_header_name(name: &str, flag: &str) -> Result<(), String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(format!("{flag} must be an ASCII header token using only [A-Za-z0-9-]"));
    }
    let lower = name.to_ascii_lowercase();
    let auth_or_reserved = lower.contains("authorization")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower == "auth"
        || lower.starts_with("x-auth")
        || matches!(lower.as_str(), "cookie" | "set-cookie" | "content-type" | "user-agent" | "host" | "content-length");
    if auth_or_reserved {
        return Err(format!("{flag} must not override authentication or reserved HTTP headers"));
    }
    Ok(())
}

pub(crate) fn session_component(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '-' {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() { "x".to_string() } else { trimmed.to_string() }
}

/// Mode-2B grounding bridge: append cited supporting passages for active facts
/// when those exact citation tokens are not already present in the retrieved
/// passage set. Uses the authenticated citation-open endpoint, so ACLs and
/// token verification remain server-enforced. Best-effort and bounded.
pub(crate) fn bridge_fact_citations(cache: &mut CitationCache<'_>, response: &Value, facts_response: Option<&Value>) -> (Value, usize, usize) {
    let Some(fr) = facts_response else { return (response.clone(), 0, 0) };
    let mut out = response.clone();
    let mut passages = out["passages"].as_array().cloned().unwrap_or_default();
    let mut have: std::collections::BTreeSet<String> = passages.iter().filter_map(|p| p["citation"].as_str().map(str::to_string)).collect();
    let mut added = 0usize;
    let mut checked = 0usize;
    let mut ok = 0usize;
    for fact in fr["facts"].as_array().cloned().unwrap_or_default() {
        if !matches!(fact["status"].as_str().unwrap_or(""), "active" | "conflicted") { continue; }
        for tok in fact["citations"].as_array().cloned().unwrap_or_default().iter().filter_map(Value::as_str) {
            if added >= 6 || tok.is_empty() || have.contains(tok) { continue; }
            checked += 1;
            let Some(v) = cache.open(tok) else { continue };
            ok += 1;
            let rank = passages.len() as u64 + 1;
            passages.push(json!({
                "rank": rank,
                "passage_id": v["passage_id"].as_str().unwrap_or(""),
                "revision": v["revision"].as_str().unwrap_or(""),
                "section": v["section"].as_str().unwrap_or(""),
                "occurred_at": v["occurred_at"].as_str().unwrap_or(""),
                "citation": tok,
                "text": v["text"].as_str().unwrap_or(""),
                "grounded_by_fact": fact["fact_id"].as_str().unwrap_or(""),
            }));
            have.insert(tok.to_string());
            added += 1;
        }
    }
    out["passages"] = json!(passages);
    (out, checked, ok)
}


/// Everything the consolidated mode-2 retrieval bundle produces for one
/// question, shared verbatim by locomo and longmemeval. Timing fields are the
/// pure endpoint latencies (benchmark-side citation auditing excluded by
/// construction); `cites_*` are the audit counts the caller folds into its
/// own totals.
pub(crate) struct ConsolidatedRetrieval {
    pub resp: Value,
    pub resp_valid: bool,
    pub facts_resp: Option<Value>,
    pub facts_valid: bool,
    pub profile_resp: Option<Value>,
    pub compacted: Option<Compaction>,
    pub profile_valid: bool,
    pub profile_gated_in: bool,
    pub bundle_ms: f64,
    pub passage_ms: f64,
    pub fact_ms: Option<f64>,
    pub profile_ms: Option<f64>,
    pub cites_checked: usize,
    pub cites_ok: usize,
}

/// The consolidated-arm retrieval pipeline, one source of truth for both
/// multi-session benchmarks: soft passage search, optional strict facts
/// search, intent-gated entity-profile fetch, exactly-once compaction against
/// the same facts array the reader sees, and fact-citation bridging into the
/// soft response. Behavior is bit-for-bit the previously duplicated inline
/// blocks; every verification flows through the caller's citation cache.
#[allow(clippy::too_many_arguments)]
pub(crate) fn consolidated_retrieval(
    rest: &str,
    cache: &mut CitationCache<'_>,
    consolidate_profile_facts: bool,
    question: &str,
    top_k: usize,
    as_of: Option<&str>,
    compaction: &mut ProfileCompactionTotals,
    profile_packing: &str,
    profile_token_budget: usize,
    adaptive: bool,
    max_tier: Option<&str>,
) -> ConsolidatedRetrieval {
    let mut cites_checked = 0;
    let mut cites_ok = 0;
    let mut bundle_ms = 0.0f64;
    let t = std::time::Instant::now();
    let resp = search_soft_m2(rest, "owner-key", question, mem_core::search::plan::planned_top_k(question, top_k.max(14)), as_of, true, adaptive, max_tier);
    let passage_ms = t.elapsed().as_secs_f64() * 1000.0;
    bundle_ms += passage_ms;
    let resp_verif = verify_citations(cache, &resp);
    cites_checked += resp_verif.references_checked;
    cites_ok += resp_verif.references_verified;
    let resp_status = resp["status"].as_str().unwrap_or("error");
    let resp_valid = retrieval_valid(resp_status, &resp_verif);
    let mut fact_verif = EvidenceVerification::default();
    let facts_resp = if consolidate_profile_facts {
        let tf = std::time::Instant::now();
        let fr = facts_search(rest, "owner-key", question, mem_core::search::plan::planned_top_k(question, top_k.max(14)), as_of);
        let ms = tf.elapsed().as_secs_f64() * 1000.0;
        bundle_ms += ms;
        fact_verif = verify_fact_citations(cache, &fr);
        cites_checked += fact_verif.references_checked;
        cites_ok += fact_verif.references_verified;
        Some((fr, ms))
    } else { None };
    let fact_ms = facts_resp.as_ref().map(|(_, ms)| *ms);
    let facts_resp = facts_resp.map(|(fr, _)| fr);
    let facts_valid = facts_resp.as_ref().map(|fr| retrieval_valid(fr["status"].as_str().unwrap_or("error"), &fact_verif)).unwrap_or(true);
    // Fact-citation bridging runs BEFORE the profile fetch: the bridged
    // passages are delivered to the reader verbatim, so their citations are
    // already-covered evidence and MUST join the subtractive exclusion set —
    // otherwise up to six reader-visible passages would look like net-new
    // profile evidence (I2).
    let (resp, bridge_checked, bridge_ok) = bridge_fact_citations(cache, &resp, facts_resp.as_ref());
    cites_checked += bridge_checked;
    cites_ok += bridge_ok;
    // Profile attachment is intent-gated: aggregate questions (list/count,
    // comparison, preference, current state) gain a cross-session supplement,
    // while narrow single/temporal lookups skip the endpoint entirely so
    // profiles cannot dilute one concrete passage detail. In core mode the
    // gate lives server-side (pre-SQL, lock-free), so the bench always calls
    // and the endpoint decides — exactly what production callers do.
    let core_mode = profile_packing == "core";
    let fetch_profile = consolidate_profile_facts
        && (core_mode || mem_core::search::plan::should_attach_entity_profile(question));
    let mut profile_ms = None;
    let mut profile_gated_in = false;
    let (profile_resp, profile_valid) = if fetch_profile {
        let tp = std::time::Instant::now();
        let pr = if core_mode {
            // Subtractive exclusions are exactly what the reader already
            // sees: the retrieved passage citations and the strict facts
            // array. Net-new cross-session evidence is everything else.
            let exclude_fact_ids: Vec<String> = facts_resp.as_ref()
                .and_then(|fr| fr["facts"].as_array())
                .map(|fs| fs.iter().filter_map(|f| f["fact_id"].as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            let exclude_citations: Vec<String> = resp["passages"].as_array().cloned().unwrap_or_default()
                .iter().filter_map(|p| p["citation"].as_str().map(str::to_string)).collect();
            facts_profile_packed(rest, "owner-key", question, as_of, 80, &ProfilePackCall {
                token_budget: profile_token_budget,
                exclude_fact_ids: &exclude_fact_ids,
                exclude_citations: &exclude_citations,
            })
        } else {
            facts_profile(rest, "owner-key", question, as_of, 80)
        };
        let ms = tp.elapsed().as_secs_f64() * 1000.0;
        profile_ms = Some(ms);
        bundle_ms += ms;
        let pv = verify_profile_citations(cache, &pr);
        cites_checked += pv.references_checked;
        cites_ok += pv.references_verified;
        let valid = matches!(pr["status"].as_str().unwrap_or("error"), "ok"|"insufficient_context") && pv.is_valid();
        if core_mode {
            compaction.record_core_packing(&pr);
            // Core-mode gating is a server decision: count actual attachments.
            profile_gated_in = pr["packing"]["gate_decision"].as_str() == Some("attached");
        } else {
            profile_gated_in = true;
        }
        (Some(pr), valid)
    } else { (None, true) };
    // Compaction runs exactly ONCE per question against the same facts array
    // the reader sees; the compacted vector is reused verbatim for
    // instrumentation and both reader payloads. In core mode the endpoint
    // already applied whole-item token budgeting, relevance filtering and
    // evidence-gap gating — the bench projection is schema-only.
    let compacted = profile_resp.as_ref().map(|pr| if core_mode {
        Compaction { profiles: format_packed_profiles(pr), emptied_by_dedup: false }
    } else {
        compact_entity_profiles(pr, PROFILE_COMPACTION_BUDGET, facts_resp.as_ref())
    });
    // record_compacted verifies every surviving reader-visible citation
    // through the shared cache in BOTH modes — 100% verification preserved.
    if let (Some(pr), Some(c)) = (profile_resp.as_ref(), compacted.as_ref()) {
        compaction.record_compacted(cache, pr, c);
    }
    ConsolidatedRetrieval {
        resp, resp_valid, facts_resp, facts_valid, profile_resp, compacted,
        profile_valid, profile_gated_in, bundle_ms, passage_ms, fact_ms, profile_ms,
        cites_checked, cites_ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "offline diagnostic: set MEM_PROBE_DB, MEM_PROBE_PROJECT, MEM_PROBE_QUERY and MEM_PROBE_DATE"]
    fn replay_cached_profile() {
        let db = mem_brand::env_var("PROBE_DB").unwrap();
        let project = mem_brand::env_var("PROBE_PROJECT").unwrap();
        let query = mem_brand::env_var("PROBE_QUERY").unwrap();
        let date = mem_brand::env_var("PROBE_DATE").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let copy = tmp.path().join("probe.db");
        std::fs::copy(db, &copy).unwrap();
        if mem_brand::env_var("PROBE_REBUILD").as_deref() == Ok("1") {
            // Cached stores may predate the current FTS indexing semantics;
            // rebuild derived state so the probe measures the index layout a
            // fresh consolidation would produce. Durable rows and embeddings
            // are untouched.
            let store = mem_core::store::Store::open(&copy).unwrap();
            store.rebuild_index().unwrap();
            drop(store);
        }
        let policy = tmp.path().join("policy.json");
        std::fs::write(&policy, json!({"keys":{"owner-key":{
            "installation":"bench-owner", "projects":[project], "owner":true
        }}}).to_string()).unwrap();
        let server = spawn_server(&copy, &policy);
        let top_k = mem_core::search::plan::planned_top_k(&query, 14);
        let gated = mem_core::search::plan::should_attach_entity_profile(&query);
        let facts = facts_search(&server.rest, "owner-key", &query, top_k, Some(&date));
        let profile = facts_profile(&server.rest, "owner-key", &query, Some(&date), 80);
        let result = compact_entity_profiles(&profile, PROFILE_COMPACTION_BUDGET, Some(&facts));
        let unique = std::cell::Cell::new(0);
        let mut cache = CitationCache::new(&server.rest, "owner-key", &unique);
        for verif in [
            verify_fact_citations(&mut cache, &facts),
            verify_profile_citations(&mut cache, &profile),
            verify_compacted_profile_citations(&mut cache, &result.profiles),
        ] {
            assert!(verif.is_valid(), "citation integrity failure: {verif:?}");
        }
        println!("probe: {}", json!({"gated":gated, "top_k":top_k, "facts":facts["facts"],
            "raw":profile["entity_profiles"], "compacted":result.profiles}));
    }

    /// A dead-endpoint cache: every open attempt fails, but malformed
    /// evidence is invalid before any open is even attempted.
    fn dead_cache<'a>(unique: &'a std::cell::Cell<usize>) -> CitationCache<'a> {
        CitationCache::new("http://127.0.0.1:9", "owner-key", unique)
    }

    #[test]
    fn legitimate_empty_abstention_is_valid_and_malformed_arrays_are_not() {
        let unique = std::cell::Cell::new(0);
        let mut cache = dead_cache(&unique);

        // Legitimate abstention: zero items, zero references — valid.
        let empty = verify_fact_citations(&mut cache, &json!({"status":"insufficient_context","facts":[]}));
        assert_eq!(empty, EvidenceVerification::default());
        assert!(retrieval_valid("insufficient_context", &empty));

        // Fact with an empty citations array: invalid before any open.
        let empty_array = verify_fact_citations(&mut cache, &json!({"facts":[{"fact_id":"f1","citations":[]}] }));
        assert_eq!(empty_array.evidence_items, 1);
        assert!(empty_array.invalid_items >= 1, "empty citations array must invalidate: {empty_array:?}");
        assert!(!empty_array.is_valid());

        // Missing citations field entirely: invalid.
        let missing = verify_fact_citations(&mut cache, &json!({"facts":[{"fact_id":"f1"}]}));
        assert!(missing.invalid_items >= 1 && !missing.is_valid());

        // Array containing an empty string token: invalid.
        let empty_token = verify_fact_citations(&mut cache, &json!({"facts":[{"fact_id":"f1","citations":[""]}] }));
        assert!(empty_token.invalid_items >= 1 && !empty_token.is_valid());

        // Profile items follow the same rule.
        let profile = verify_profile_citations(&mut cache, &json!({"entity_profiles":[{"categories":[{"items":[{"citations":[]}]}]}]}));
        assert!(profile.invalid_items >= 1 && !profile.is_valid());

        // A brief entry with a missing or empty citation is invalid.
        let brief_missing = verify_brief_citations(&mut cache, &json!({"checkpoints":[{"text":"x"}], "lessons":[]}));
        assert!(brief_missing.invalid_items >= 1 && !brief_missing.is_valid());
        let brief_empty = verify_brief_citations(&mut cache, &json!({"checkpoints":[{"text":"x","citation":""}], "lessons":[]}));
        assert!(brief_empty.invalid_items >= 1 && !brief_empty.is_valid());
        // A brief entry whose citation does not resolve is invalid.
        let brief_broken = verify_brief_citations(&mut cache, &json!({"checkpoints":[{"text":"x","citation":"deadbeef"}], "lessons":[]}));
        assert_eq!(brief_broken.references_checked, 1);
        assert_eq!(brief_broken.references_verified, 0);
        assert!(!brief_broken.is_valid());

        // A passage whose token does not resolve is invalid; an empty token
        // is invalid before resolution.
        let passage_broken = verify_citations(&mut cache, &json!({"passages":[{"passage_id":"r#p1","revision":"r","citation":"deadbeef"}]}));
        assert!(!passage_broken.is_valid());
        let passage_empty = verify_citations(&mut cache, &json!({"passages":[{"passage_id":"r#p1","revision":"r","citation":""}]}));
        assert!(passage_empty.invalid_items >= 1 && !passage_empty.is_valid());
    }

    #[test]
    fn passage_identity_mismatch_is_invalid_and_matching_tokens_are_valid() {
        // Real server with one imported revision: citation tokens resolve
        // truthfully, so identity comparison is exercised end to end.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cite.db");
        {
            let mut store = mem_core::store::Store::open(&db).unwrap();
            let text = "Alice likes mint tea every morning.";
            let entry: mem_core::types::ManifestEntry = serde_json::from_value(json!({
                "article_id": "a", "title": "a", "revision": "r1", "bytes": text.len(),
                "sha256": mem_core::citation::sha256_hex(text.as_bytes()),
                "file": "a.txt", "project": "alpha", "occurred_at": "2026-01-01"
            })).unwrap();
            store.import_snapshot(&entry, text.as_bytes()).unwrap();
        }
        let policy = dir.path().join("policy.json");
        std::fs::write(&policy, json!({"keys":{"owner-key":{"installation":"bench","projects":["alpha"],"owner":true}}}).to_string()).unwrap();
        let server = spawn_server(&db, &policy);
        let resp = post_json(&server.rest, "owner-key", "/v1/search", json!({"query":"mint tea","as_of":"2026-02-01","top_k":3})).unwrap();
        let passage = resp["passages"].as_array().and_then(|a| a.first()).cloned().expect("a passage");
        let token = passage["citation"].as_str().unwrap().to_string();
        let unique = std::cell::Cell::new(0);
        let mut cache = CitationCache::new(&server.rest, "owner-key", &unique);

        // Matching identity: valid.
        let good = verify_citations(&mut cache, &json!({"passages":[passage]}));
        assert!(good.is_valid(), "matching citation must verify: {good:?}");
        assert_eq!(good.references_checked, 1);
        assert_eq!(good.references_verified, 1);

        // Same token, wrong passage identity: invalid even though the open succeeds.
        let mut wrong = passage.clone();
        wrong["passage_id"] = json!("other#p9");
        let bad = verify_citations(&mut cache, &json!({"passages":[wrong]}));
        assert!(!bad.is_valid(), "identity mismatch must invalidate: {bad:?}");
        assert!(bad.invalid_items >= 1);

        // Fact/profile/brief entries carrying the real token verify cleanly.
        let fact = verify_fact_citations(&mut cache, &json!({"facts":[{"fact_id":"f","citations":[token]}]}));
        assert!(fact.is_valid(), "resolvable fact citation must verify: {fact:?}");
    }

    /// I2 regression: facts grounded in a passage that reaches the reader
    /// ONLY through fact-citation bridging must count as already-covered
    /// evidence for the core-mode profile fetch. Thirty facts share one
    /// filler passage; the facts endpoint returns a strict subset, so the
    /// unretrieved remainder is invisible to `exclude_fact_ids` and can only
    /// be covered through the bridged passage citation. Pre-fix the bridge
    /// ran after the profile fetch, the remainder looked net-new, and the
    /// profile attached; post-fix the response must gate out with zero
    /// net-new items.
    #[test]
    fn bridged_passage_counts_as_covered_evidence_in_core_mode() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("i2.db");
        // The filler lines stay in ONE passage (no blank lines between them);
        // forty travel-rich decoys outrank it for the city query in both
        // lexical and dense recall, so the filler never appears in the
        // initial soft response — bridging is its only path to the reader.
        let filler_lines: Vec<String> = (0..30)
            .map(|i| format!("Ledger sheet {} was initialed and countersigned by the night clerk.", i + 1))
            .collect();
        let filler = filler_lines.join("\n");
        // Genuinely varied travel narratives: distinct vocabulary per decoy so
        // near-duplicate suppression never collapses them, and every one
        // outranks the bureaucratic filler for the city question in both
        // lexical and dense recall.
        let cities = ["Lisbon", "Prague", "Vienna", "Oslo", "Ghent", "Porto", "Bruges", "Turin",
            "Krakow", "Bergen", "Lyon", "Seville", "Bilbao", "Tallinn", "Riga", "Vilnius",
            "Zagreb", "Split", "Dresden", "Leipzig", "Utrecht", "Leiden", "Antwerp", "Basel",
            "Lausanne", "Graz", "Salzburg", "Innsbruck", "Bologna", "Parma", "Modena", "Aarhus",
            "Odense", "Malmö", "Uppsala", "Tampere", "Turku", "Cork", "Galway", "Valetta"];
        let verbs = ["visited", "toured", "explored", "crossed", "roamed"];
        let frames = [
            "A traveler {v} the city of {c} and recorded every stop of the journey in a worn notebook.",
            "During spring the group {v} {c}, spending evenings comparing the harbor lights.",
            "The expedition {v} {c} before dawn, climbing the old citadel for the view.",
            "Nobody forgot how the cyclists {v} {c} in the rain and still smiled for the photograph.",
            "By autumn the crew had {v} {c} twice, once by rail and once along the coastal road.",
        ];
        let decoys: Vec<String> = cities.iter().enumerate()
            .map(|(i, c)| frames[i % frames.len()].replace("{v}", verbs[i % verbs.len()]).replace("{c}", c))
            .collect();
        let text = format!("{filler}\n\n{}", decoys.join("\n\n"));
        {
            let mut store = mem_core::store::Store::open(&db).unwrap();
            let entry: mem_core::types::ManifestEntry = serde_json::from_value(json!({
                "article_id": "a", "title": "a", "revision": "i2-r1", "bytes": text.len(),
                "sha256": mem_core::citation::sha256_hex(text.as_bytes()),
                "file": "a.txt", "project": "alpha", "occurred_at": "2026-01-01"
            })).unwrap();
            store.import_snapshot(&entry, text.as_bytes()).unwrap();
            store.rebuild_index().unwrap();
        }
        let policy = dir.path().join("policy.json");
        std::fs::write(&policy, json!({"keys":{"owner-key":{"installation":"bench","projects":["alpha"],"owner":true}}}).to_string()).unwrap();
        let server = spawn_server(&db, &policy);

        // Ground each fact in its own filler line inside the shared passage.
        let detail = HTTP.get(&format!("{}/v1/revisions/i2-r1", server.rest)).set(mem_brand::AUTH_HEADER, "owner-key").call()
            .expect("revision detail").into_json::<Value>().expect("revision json");
        let passages = detail["passages"].as_array().cloned().unwrap_or_default();
        let filler_pid = passages.iter()
            .find(|p| p["text"].as_str().unwrap_or("").contains("Ledger sheet 1"))
            .and_then(|p| p["passage_id"].as_str().map(str::to_string))
            .expect("filler passage id");
        let filler_text = passages.iter()
            .find(|p| p["passage_id"].as_str() == Some(&filler_pid))
            .and_then(|p| p["text"].as_str().map(str::to_string))
            .unwrap();
        for (i, line) in filler_lines.iter().enumerate() {
            let start = filler_text.find(line.as_str()).unwrap();
            let support = json!({"passage_id": filler_pid, "span_start": start, "span_end": start + line.len(),
                "span_digest": mem_core::facts::sha256_span_prefix(&filler_text.as_bytes()[start..start + line.len()])});
            let body = json!({
                "idempotency_key": format!("i2-fact-{i}"), "project": "alpha", "subject": "Alice",
                "predicate": "visited", "object_text": format!("City{}", i + 1),
                "slot_cardinality": "multi", "valid_from": "2026-01-01", "supports": [support],
            });
            let receipt = post_json(&server.rest, "owner-key", "/v1/facts", body)
                .unwrap_or_else(|e| panic!("fact write {i}: {e}"));
            assert!(matches!(receipt["status"].as_str().unwrap_or(""), "inserted" | "already_present"), "{receipt}");
        }

        let unique = std::cell::Cell::new(0);
        let mut cache = CitationCache::new(&server.rest, "owner-key", &unique);
        let mut compaction = ProfileCompactionTotals::default();
        let out = consolidated_retrieval(
            &server.rest, &mut cache, true, "Which cities has Alice visited?",
            8, Some("2026-02-01"), &mut compaction, "core", 600, false, None,
        );

        // The discrimination scenario must genuinely exist: a strict subset
        // of the thirty facts retrieved, so the unretrieved remainder is not
        // in `exclude_fact_ids` and only the bridged citation can cover it.
        let retrieved = out.facts_resp.as_ref().and_then(|fr| fr["facts"].as_array()).map(|f| f.len()).unwrap_or(0);
        assert!(retrieved > 0 && retrieved < 30, "need a strict subset of facts retrieved for the reproduction, got {retrieved}");
        // The filler passage reached the reader exclusively through bridging.
        let bridged: Vec<&Value> = out.resp["passages"].as_array().map(|ps| ps.iter().filter(|p| p["passage_id"].as_str() == Some(&filler_pid)).collect()).unwrap_or_default();
        assert_eq!(bridged.len(), 1, "filler passage must reach the reader exactly once");
        assert!(bridged[0]["grounded_by_fact"].is_string(), "filler passage must arrive via bridging, not retrieval: {}", bridged[0]);
        // Post-fix outcome: every fact is covered — the profile gates out
        // with zero net-new items instead of attaching covered evidence.
        let pr = out.profile_resp.expect("core mode always fetches the profile");
        let packing = &pr["packing"];
        assert_eq!(packing["gate_decision"].as_str().unwrap_or(""), "gated_out_no_evidence_gap", "{pr}");
        assert_eq!(packing["items_kept"].as_u64().unwrap_or(1), 0, "{packing}");
        assert_eq!(packing["net_new_items_kept"].as_u64().unwrap_or(1), 0, "{packing}");
        assert!(packing["dropped_by_passage_overlap"].as_u64().unwrap_or(0) > 0, "coverage must come through passage overlap: {packing}");
    }

    /// K6 (F4): consolidated_retrieval must forward the adaptive execution
    /// configuration to /v1/search — the consolidated arm of the benchmark
    /// measures the same retrieval pipeline the per-question arm does.
    #[test]
    fn consolidated_retrieval_forwards_adaptive_config() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("k6.db");
        let text = "Ryan Dahl created Node.js in 2009. Node.js is a JavaScript runtime built on the V8 engine.";
        {
            let mut store = mem_core::store::Store::open(&db).unwrap();
            let entry: mem_core::types::ManifestEntry = serde_json::from_value(json!({
                "article_id": "a", "title": "a", "revision": "k6-r1", "bytes": text.len(),
                "sha256": mem_core::citation::sha256_hex(text.as_bytes()),
                "file": "a.txt", "project": "alpha", "occurred_at": "2026-01-01"
            })).unwrap();
            store.import_snapshot(&entry, text.as_bytes()).unwrap();
            store.rebuild_index().unwrap();
        }
        let policy = dir.path().join("policy.json");
        std::fs::write(&policy, json!({"keys":{"owner-key":{"installation":"bench","projects":["alpha"],"owner":true}}}).to_string()).unwrap();
        let server = spawn_server(&db, &policy);
        let unique = std::cell::Cell::new(0);
        let mut cache = CitationCache::new(&server.rest, "owner-key", &unique);
        let mut compaction = ProfileCompactionTotals::default();
        let out = consolidated_retrieval(
            &server.rest, &mut cache, false, "Who created Node.js?",
            3, Some("2026-06-01"), &mut compaction, "core", 600, true, Some("L1"),
        );
        let exec = &out.resp["execution"];
        assert!(exec.is_object(), "the adaptive trace must be present — adaptive config reached the server: {}", out.resp);
        assert_eq!(exec["max_tier"].as_str(), Some("L1"), "max_tier forwarded verbatim: {exec}");
        let executed = exec["tier_executed"].as_str().unwrap_or("");
        assert!(matches!(executed, "L0" | "L1"), "the ladder is genuinely capped at L1, not legacy/uncapped: {executed}");
        // Control: the same consolidated call without adaptive config carries
        // no adaptive trace at all.
        let mut cache2 = CitationCache::new(&server.rest, "owner-key", &unique);
        let out2 = consolidated_retrieval(
            &server.rest, &mut cache2, false, "Who created Node.js?",
            3, Some("2026-06-01"), &mut compaction, "core", 600, false, None,
        );
        assert!(out2.resp["execution"].is_null(), "legacy consolidated retrieval carries no adaptive trace: {}", out2.resp["execution"]);
    }

    #[test]
    fn compact_entity_profiles_drops_overbudget_items_without_truncating_text() {
        let long_subject = format!("{}-subject", "s".repeat(120));
        let long_object = format!("{}-object", "o".repeat(500));
        let response = json!({"entity_profiles":[{"entity":"Alice","categories":[{"name":"work","items":[
            {"subject":long_subject,"predicate":"uses_tool","object":long_object,"valid_from":"2026-01-01","tags":[],"citations":["abc"]},
            {"subject":"Alice","predicate":"lives_in","object":"Paris","valid_from":"2026-01-01","tags":[],"citations":["def"]}
        ]}]}]});
        let compact = compact_entity_profiles(&response, 400, None).profiles;
        let mut retained = Vec::new();
        for profile in compact {
            for category in profile["categories"].as_array().unwrap() {
                for item in category["items"].as_array().unwrap() {
                    retained.push(item.clone());
                }
            }
        }
        assert!(!retained.is_empty());
        assert!(retained.iter().all(|i| !i["subject"].as_str().unwrap().ends_with('…') && !i["object"].as_str().unwrap().ends_with('…')));
        assert!(!retained.iter().any(|i| i["object"].as_str().unwrap() == long_object), "over-budget whole item must be dropped, not truncated");
        assert!(retained.iter().any(|i| i["object"] == "Paris"), "the intact fitting item remains complete");
    }

    #[test]
    fn compact_entity_profiles_never_drops_profile_when_one_item_fits() {
        let response = json!({"entity_profiles":[{"entity":"Alice","categories":[{"name":"work","items":[
            {"subject":"Alice","predicate":"uses_tool","object":"camera","valid_from":"2026-01-01","relevance_rank":1,"tags":[],"citations":["abc"]}
        ]}]}]});
        let full = compact_entity_profiles(&response, 10000, None).profiles;
        let exact_len = serde_json::to_string(&full).unwrap().len();
        let compact = compact_entity_profiles(&response, exact_len, None).profiles;
        assert!(!compact.is_empty());
        assert!(serde_json::to_string(&compact).unwrap().len() <= exact_len);
    }

    #[test]
    fn compact_entity_profiles_selects_query_relevant_items_before_chronology() {
        let mut items = Vec::new();
        for i in 0..55 {
            let (obj, rank) = if i == 50 { ("books".to_string(), 1) } else { (format!("swimming {i}"), i + 2) };
            items.push(json!({"subject":"Alice","predicate":"did_activity","object":obj,"valid_from":format!("2026-01-{:02}", (i%28)+1),"relevance_rank":rank,"tags":[],"citations":["abc"]}));
        }
        let response = json!({"entity_profiles":[{"entity":"Alice","categories":[{"name":"activities","items":items}]}]});
        let compact = compact_entity_profiles(&response, 1200, None).profiles;
        let retained = compact.iter().flat_map(|p| p["categories"].as_array().unwrap().iter()).flat_map(|c| c["items"].as_array().unwrap().iter()).collect::<Vec<_>>();
        assert!(retained.iter().any(|i| i["object"] == "books"), "rank-1 book item retained before earlier swimming chronology");
    }

    #[test]
    fn compaction_preserves_project_local_entity_identity() {
        // Two distinct project-local entities sharing one display name must
        // never merge in the reader payload: grouping is by entity_id, and
        // the display label is disambiguated so the reader cannot confuse
        // the two Alices.
        let response = json!({"entity_profiles":[
            {"entity":"Alice","entity_id":"ent-alpha-alice","categories":[{"name":"work","items":[
                {"subject":"Alice","predicate":"works_at","object":"Acme","valid_from":"2026-01-01","relevance_rank":1,"tags":[],"citations":["abc"]}
            ]}]},
            {"entity":"Alice","entity_id":"ent-beta-alice","categories":[{"name":"work","items":[
                {"subject":"Alice","predicate":"works_at","object":"Globex","valid_from":"2026-01-01","relevance_rank":2,"tags":[],"citations":["def"]}
            ]}]}
        ]});
        let compact = compact_entity_profiles(&response, 10000, None).profiles;
        assert_eq!(compact.len(), 2, "distinct entity_ids never merge into one profile");
        let ids: std::collections::HashSet<&str> = compact.iter().map(|p| p["entity_id"].as_str().unwrap()).collect();
        assert!(ids.contains("ent-alpha-alice") && ids.contains("ent-beta-alice"));
        let labels: Vec<&str> = compact.iter().map(|p| p["entity"].as_str().unwrap()).collect();
        assert!(labels.iter().all(|l| l.contains('[') && l.contains("ent-")), "same-name entities are disambiguated, got {labels:?}");
        // A single entity keeps its clean display name.
        let one = json!({"entity_profiles":[
            {"entity":"Alice","entity_id":"ent-alpha-alice","categories":[{"name":"work","items":[
                {"subject":"Alice","predicate":"works_at","object":"Acme","valid_from":"2026-01-01","relevance_rank":1,"tags":[],"citations":["abc"]}
            ]}]}
        ]});
        let compact_one = compact_entity_profiles(&one, 10000, None).profiles;
        assert_eq!(compact_one[0]["entity"].as_str().unwrap(), "Alice");
        assert_eq!(compact_one[0]["entity_id"].as_str().unwrap(), "ent-alpha-alice");
    }

    #[test]
    fn compaction_omits_relevance_rank_from_reader_output() {
        let response = json!({"entity_profiles":[{"entity":"Alice","entity_id":"ent-a","categories":[{"name":"work","items":[
            {"subject":"Alice","predicate":"uses_tool","object":"camera","valid_from":"2026-01-01","relevance_rank":1,"tags":[],"citations":["abc"]}
        ]}]}]});
        let compact = compact_entity_profiles(&response, 10000, None).profiles;
        let serialized = serde_json::to_string(&compact).unwrap();
        assert!(!serialized.contains("relevance_rank"), "relevance_rank is selection scaffolding, never reader-visible: {serialized}");
    }

    #[test]
    fn retrieval_valid_requires_verified_citations_not_just_status() {
        let valid = |items: usize, checked: usize, verified: usize, invalid: usize| EvidenceVerification {
            evidence_items: items, references_checked: checked, references_verified: verified, invalid_items: invalid,
        };
        assert!(retrieval_valid("ok", &valid(3, 3, 3, 0)));
        assert!(retrieval_valid("insufficient_context", &EvidenceVerification::default()), "legitimate empty abstention is valid");
        assert!(retrieval_valid("conflicting_evidence", &valid(2, 2, 2, 0)));
        assert!(!retrieval_valid("ok", &valid(3, 3, 2, 0)), "one failed citation open invalidates the response");
        assert!(!retrieval_valid("ok", &valid(1, 1, 0, 0)));
        assert!(!retrieval_valid("ok", &valid(1, 0, 0, 1)), "a missing/empty citation array is invalid even with zero references");
        assert!(!retrieval_valid("error", &EvidenceVerification::default()));
        assert!(!retrieval_valid("conflicting_evidence", &valid(2, 2, 1, 0)));
    }

    #[test]
    fn compaction_keeps_separate_occurrences_and_distinct_ids() {
        let jan = json!({"subject":"Alice","predicate":"visited","object":"Paris","valid_from":"2026-01-10"});
        let mut march = jan.clone();
        march["valid_from"] = json!("2026-03-15");
        let make = |items: Value| json!({"entity_profiles":[{"entity":"Alice","categories":[{"name":"travel","items":items}]}]});
        let facts = json!({"facts":[march]});
        let result = compact_entity_profiles(&make(json!([jan, march])), 2400, Some(&facts));
        let items = &result.profiles[0]["categories"][0]["items"];
        assert_eq!(items.as_array().unwrap().len(), 1);
        assert_eq!(items[0]["valid_from"], "2026-01-10");
        let one = make(json!([march]));
        assert!(compact_entity_profiles(&one, 2400, Some(&facts)).emptied_by_dedup);
        assert!(!compact_entity_profiles(&one, 1, None).emptied_by_dedup);
        let mut other = march.clone();
        other["fact_id"] = json!("other");
        march["fact_id"] = json!("original");
        let result = compact_entity_profiles(&make(json!([march, other])), 2400, Some(&json!({"facts":[march]})));
        assert_eq!(compacted_profile_items(&result.profiles), 1);
        assert!(!json!(result.profiles).to_string().contains("fact_id"));
    }

    #[test]
    fn compaction_drops_items_duplicated_in_reader_facts() {
        // The facts array already carries Alice/likes/tea; the profile copy of
        // the same normalized triple is pure dilution and must be dropped,
        // while the net-new coffee item survives.
        let response = json!({"entity_profiles":[{"entity":"Alice","entity_id":"ent-a","categories":[{"name":"preferences","items":[
            {"subject":"Alice","predicate":"likes","object":"Tea","valid_from":"2026-01-01","relevance_rank":1,"tags":[],"citations":["abc"]},
            {"subject":"Alice","predicate":"likes","object":"coffee","valid_from":"2026-01-02","relevance_rank":2,"tags":[],"citations":["def"]}
        ]}]}]});
        let facts = json!({"facts":[
            {"subject":"alice","predicate":"Likes","object":"tea","valid_from":"2026-01-01"}
        ]});
        let compact = compact_entity_profiles(&response, 10000, Some(&facts)).profiles;
        let objects: Vec<&str> = compact.iter()
            .flat_map(|p| p["categories"].as_array().unwrap().iter())
            .flat_map(|c| c["items"].as_array().unwrap().iter())
            .filter_map(|i| i["object"].as_str())
            .collect();
        assert_eq!(objects, vec!["coffee"], "normalized duplicate is dropped, net-new item survives: {objects:?}");
    }

    #[test]
    fn norm_text_collapses_case_and_whitespace() {
        assert_eq!(norm_text("  Hello\n\tWORLD  "), "hello world");
    }

    fn one_shot_http(status: u16, body: &'static str) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut data = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let n = stream.read(&mut buf).expect("read request");
                if n == 0 { break; }
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data);
                if let Some(pos) = text.find("\r\n\r\n") {
                    let len = text[..pos].lines()
                        .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse::<usize>().ok()))
                        .unwrap_or(0);
                    if data.len() >= pos + 4 + len { break; }
                }
            }
            let reason = if status == 200 { "OK" } else { "Internal Server Error" };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).expect("write response");
            stream.flush().expect("flush response");
            let _ = stream.shutdown(std::net::Shutdown::Both);
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn valid_empty_brief_is_ok_not_error() {
        let (rest, handle) = one_shot_http(200, r#"{"project":"p","checkpoints":[],"lessons":[]}"#);
        let brief = brief(&rest, "k", "p", None).expect("valid empty brief must be Ok");
        assert_eq!(brief["project"], "p");
        assert!(brief["checkpoints"].as_array().expect("checkpoints").is_empty());
        assert!(brief["lessons"].as_array().expect("lessons").is_empty());
        handle.join().expect("server thread");
    }

    #[test]
    fn http_error_brief_is_error_not_empty_brief() {
        let (rest, handle) = one_shot_http(500, r#"{"error":"boom"}"#);
        let err = brief(&rest, "k", "p", None).expect_err("HTTP 500 must surface");
        assert!(err.contains("http 500"), "{err}");
        handle.join().expect("server thread");
    }

    #[test]
    fn transport_error_brief_is_error_not_empty_brief() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        let err = brief(&format!("http://{addr}"), "k", "p", None).expect_err("closed port must surface");
        assert!(err.contains("transport"), "{err}");
    }

    #[test]
    fn instrument_errors_force_incomplete_exit_three() {
        assert_eq!(instrumented_exit_code(0), 0);
        assert_eq!(instrumented_exit_code(1), 3);
    }

    /// M4-A offline dev-slice diagnostic: replays the 304 dev-seen LoCoMo-2
    /// questions (conv-26, conv-30) against READ-ONLY-copied cached
    /// consolidated stores, comparing the legacy 2,400-character bench
    /// compaction against core packing at token budgets 300/600/1000. Zero LLM
    /// calls — the server embedder/reranker/verifier are local ONNX models.
    /// Run: cargo test --release -p mem-bench --bin mem-bench m4a_devslice -- --ignored --nocapture
    #[test]
    #[ignore = "offline diagnostic over cached dev-slice stores"]
    fn m4a_devslice_offline_diagnostic() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let ws = manifest.parent().and_then(|p| p.parent()).expect("workspace root");
        let cache_dir = mem_brand::env_var("M4A_DIAG_CACHE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| ws.join(".local/m36d-cert/locomo10-cache"));
        let fixture_raw = std::fs::read_to_string(ws.join("fixtures/benchmarks/locomo10.json")).expect("locomo10 fixture");
        let fixture: Value = serde_json::from_str(&fixture_raw).expect("parse locomo10");

        let budgets = [300usize, 600, 1000];
        let mut rows: Vec<Value> = Vec::new();
        let mut errors = 0usize;
        let mut cite_checked = 0usize;
        let mut cite_ok = 0usize;
        let mut unique_opens = 0usize;
        let mut conservation_failures = 0usize;
        let mut roster = std::collections::BTreeMap::<String, usize>::new();

        for conv_id in ["conv-26", "conv-30"] {
            // The cached consolidated stores are benchmark evidence: copy into
            // scratch and only ever open the copy.
            let entry = std::fs::read_dir(&cache_dir)
                .unwrap_or_else(|e| panic!("cache dir {}: {e}", cache_dir.display()))
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .find(|n| n.starts_with(&format!("{conv_id}-")) && n.contains(".facts-") && n.ends_with(".db"))
                .unwrap_or_else(|| panic!("no consolidated facts db cached for {conv_id}"));
            let tmp = tempfile::tempdir().unwrap();
            let copy = tmp.path().join("diag.db");
            std::fs::copy(cache_dir.join(&entry), &copy).unwrap();
            let policy = tmp.path().join("policy.json");
            std::fs::write(&policy, json!({"keys":{"owner-key":{
                "installation":"bench-owner", "projects":[conv_id], "owner":true
            }}}).to_string()).unwrap();
            let server = spawn_server(&copy, &policy);

            let conv = fixture.as_array().unwrap().iter()
                .find(|c| c["sample_id"].as_str() == Some(conv_id))
                .expect("conv in fixture");
            let body = &conv["conversation"];
            // Same max-date computation as the production harness: the latest
            // session date in the conversation, used as the question as_of.
            let mut max_date = String::new();
            for key in body.as_object().unwrap().keys() {
                if key.starts_with("session_") && key.ends_with("_date_time") {
                    let raw = body[key].as_str().unwrap_or("");
                    let date = crate::locomo::normalize_date(raw);
                    if max_date.is_empty() || date > max_date { max_date = date; }
                }
            }
            assert!(!max_date.is_empty(), "no session dates for {conv_id}");

            for qa in conv["qa"].as_array().unwrap() {
                let question = qa["question"].as_str().unwrap_or("");
                let category = format!("cat{}", qa["category"].as_u64().unwrap_or(0));
                *roster.entry(conv_id.to_string()).or_default() += 1;
                let as_of = Some(max_date.as_str());
                let top_k = mem_core::search::plan::planned_top_k(question, 14);

                // Search-side inputs are arm-independent: fetch once, then
                // bridge fact citations BEFORE building exclusions — the exact
                // corrected production ordering (I2). Bridged passages reach
                // the reader verbatim, so they are covered evidence.
                let resp = search_soft_m2(&server.rest, "owner-key", question, top_k, as_of, true, false, None);
                if resp["status"].as_str() == Some("error") { errors += 1; }
                let facts_resp = facts_search(&server.rest, "owner-key", question, top_k, as_of);
                if facts_resp["status"].as_str() == Some("error") { errors += 1; }
                let unique = std::cell::Cell::new(0usize);
                let mut cache = CitationCache::new(&server.rest, "owner-key", &unique);
                let pv = verify_citations(&mut cache, &resp);
                assert!(pv.is_valid(), "passage verification failure for {question:?}: {pv:?}");
                cite_checked += pv.references_checked;
                cite_ok += pv.references_verified;
                let fv = verify_fact_citations(&mut cache, &facts_resp);
                assert!(fv.is_valid(), "fact verification failure for {question:?}: {fv:?}");
                cite_checked += fv.references_checked;
                cite_ok += fv.references_verified;
                let (resp, bc, bo) = bridge_fact_citations(&mut cache, &resp, Some(&facts_resp));
                cite_checked += bc;
                cite_ok += bo;
                let exclude_fact_ids: Vec<String> = facts_resp["facts"].as_array().cloned().unwrap_or_default()
                    .iter().filter_map(|f| f["fact_id"].as_str().map(str::to_string)).collect();
                let exclude_citations: Vec<String> = resp["passages"].as_array().cloned().unwrap_or_default()
                    .iter().filter_map(|p| p["citation"].as_str().map(str::to_string)).collect();

                let mut row = json!({"conv": conv_id, "category": category, "question": question, "arms": {}});

                // Legacy arm: production client-side intent gate, plain profile
                // endpoint, then the historical 2,400-char bench compaction.
                if mem_core::search::plan::should_attach_entity_profile(question) {
                    let t = std::time::Instant::now();
                    let profile = facts_profile(&server.rest, "owner-key", question, as_of, 80);
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    if profile["status"].as_str() == Some("error") { errors += 1; }
                    let comp = compact_entity_profiles(&profile, PROFILE_COMPACTION_BUDGET, Some(&facts_resp));
                    let serialized = serde_json::to_string(&comp.profiles).unwrap_or_default();
                    let items: usize = comp.profiles.iter().flat_map(|p| p["categories"].as_array().cloned().unwrap_or_default())
                        .flat_map(|c| c["items"].as_array().cloned().unwrap_or_default()).count();
                    let v = verify_profile_citations(&mut cache, &profile);
                    assert!(v.is_valid(), "legacy raw profile verification failure for {question:?}: {v:?}");
                    cite_checked += v.references_checked;
                    cite_ok += v.references_verified;
                    let cv = verify_compacted_profile_citations(&mut cache, &comp.profiles);
                    assert!(cv.is_valid(), "legacy reader-visible profile verification failure for {question:?}: {cv:?}");
                    cite_checked += cv.references_checked;
                    cite_ok += cv.references_verified;
                    row["arms"]["legacy"] = json!({
                        "intent_gate_pass": true,
                        "attached": !comp.profiles.is_empty(),
                        "items": items,
                        "bytes": serialized.len(),
                        "tokens": mem_core::facts::pack::estimate_tokens(&serialized),
                        "reader_tokens": mem_core::facts::pack::estimate_tokens(&serialized),
                        "profile_ms": ms,
                    });
                } else {
                    row["arms"]["legacy"] = json!({"intent_gate_pass": false, "attached": false, "items": 0, "bytes": 0, "tokens": 0, "reader_tokens": 0, "profile_ms": 0.0});
                }

                // Core arms: server-side packing with the production exclusion
                // contract (intent gate + evidence-gap gate always on).
                for budget in budgets {
                    let t = std::time::Instant::now();
                    let pr = facts_profile_packed(&server.rest, "owner-key", question, as_of, 80, &ProfilePackCall {
                        token_budget: budget,
                        exclude_fact_ids: &exclude_fact_ids,
                        exclude_citations: &exclude_citations,
                    });
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    if pr["status"].as_str() == Some("error") { errors += 1; }
                    let v = verify_profile_citations(&mut cache, &pr);
                    assert!(v.is_valid(), "core raw profile verification failure for {question:?}: {v:?}");
                    cite_checked += v.references_checked;
                    cite_ok += v.references_verified;
                    let p = &pr["packing"];
                    // Universal counter conservation on EVERY core response.
                    let kept = p["items_kept"].as_u64().unwrap_or(0);
                    let dropped: u64 = ["dropped_by_fact_dedup", "dropped_by_duplicate_fact", "dropped_by_relevance",
                        "dropped_by_passage_overlap", "dropped_by_entity_cap", "dropped_by_budget"]
                        .iter().map(|k| p[k].as_u64().unwrap_or(0)).sum();
                    let total = p["candidates_total"].as_u64().unwrap_or(0);
                    if total != kept + dropped {
                        conservation_failures += 1;
                        println!("CONSERVATION FAILURE {question:?} budget {budget}: total {total} != kept {kept} + dropped {dropped}");
                    }
                    // Reader-visible projection: the production core-mode
                    // schema-only compaction, measured for apples-to-apples
                    // reader tokens.
                    let reader_profiles = format_packed_profiles(&pr);
                    let cv = verify_compacted_profile_citations(&mut cache, &reader_profiles);
                    assert!(cv.is_valid(), "core reader-visible profile verification failure for {question:?}: {cv:?}");
                    cite_checked += cv.references_checked;
                    cite_ok += cv.references_verified;
                    let reader_serialized = serde_json::to_string(&reader_profiles).unwrap_or_default();
                    row["arms"][format!("core-{budget}")] = json!({
                        "gate_decision": p["gate_decision"].as_str().unwrap_or("missing"),
                        "attached": p["gate_decision"].as_str() == Some("attached"),
                        "tokens": p["estimated_tokens"].as_u64().unwrap_or(0),
                        "endpoint_tokens": p["estimated_tokens"].as_u64().unwrap_or(0),
                        "reader_tokens": mem_core::facts::pack::estimate_tokens(&reader_serialized) as u64,
                        "bytes": p["serialized_bytes"].as_u64().unwrap_or(0),
                        "items_kept": p["items_kept"].as_u64().unwrap_or(0),
                        "net_new_items_kept": p["net_new_items_kept"].as_u64().unwrap_or(0),
                        "dropped_by_relevance": p["dropped_by_relevance"].as_u64().unwrap_or(0),
                        "dropped_by_fact_dedup": p["dropped_by_fact_dedup"].as_u64().unwrap_or(0),
                        "dropped_by_duplicate_fact": p["dropped_by_duplicate_fact"].as_u64().unwrap_or(0),
                        "dropped_by_passage_overlap": p["dropped_by_passage_overlap"].as_u64().unwrap_or(0),
                        "dropped_by_entity_cap": p["dropped_by_entity_cap"].as_u64().unwrap_or(0),
                        "dropped_by_budget": p["dropped_by_budget"].as_u64().unwrap_or(0),
                        "candidates_total": p["candidates_total"].as_u64().unwrap_or(0),
                        "profile_ms": ms,
                    });
                }
                unique_opens += unique.get();
                rows.push(row);
            }
        }

        // I8 roster integrity: the exact dev slice, no silent drift.
        assert_eq!(roster.get("conv-26").copied().unwrap_or(0), 199, "conv-26 roster drift: {roster:?}");
        assert_eq!(roster.get("conv-30").copied().unwrap_or(0), 105, "conv-30 roster drift: {roster:?}");
        assert_eq!(rows.len(), 304, "dev slice must be exactly 304 questions, got {}", rows.len());

        // ---- aggregate per arm x category ----
        let arm_names: Vec<String> = std::iter::once("legacy".to_string())
            .chain(budgets.iter().map(|b| format!("core-{b}"))).collect();
        let cats = ["cat1", "cat2", "cat3", "cat4", "cat5"];
        let mut report = json!({"questions": rows.len(), "errors": errors,
            "citation_references_checked": cite_checked, "citation_references_verified": cite_ok,
            "unique_citation_opens": unique_opens, "conservation_failures": conservation_failures, "arms": {}});
        println!("\n===== M4-A dev-slice diagnostic ({} questions, conv-26+conv-30) =====", rows.len());
        println!("citation references: {cite_ok}/{cite_checked} verified, unique physical opens: {unique_opens}, errors: {errors}, conservation failures: {conservation_failures}\n");
        for arm in &arm_names {
            println!("--- arm {arm} ---");
            println!("cat    total  attached  gated  endp_tok_p50  reader_tok_p50  reader_tok_mean  lat_p50ms");
            let mut arm_json = json!({});
            let mut all_lat: Vec<f64> = Vec::new();
            for cat in cats {
                let cat_rows: Vec<&Value> = rows.iter().filter(|r| r["category"].as_str() == Some(cat)).collect();
                let arms: Vec<&Value> = cat_rows.iter().map(|r| &r["arms"][arm]).collect();
                let total = arms.len();
                let attached = arms.iter().filter(|a| a["attached"].as_bool() == Some(true)).count();
                let mut endp: Vec<u64> = arms.iter().filter(|a| a["attached"].as_bool() == Some(true))
                    .filter_map(|a| a["tokens"].as_u64()).collect();
                endp.sort_unstable();
                let mut reader: Vec<u64> = arms.iter().filter(|a| a["attached"].as_bool() == Some(true))
                    .filter_map(|a| a["reader_tokens"].as_u64()).collect();
                reader.sort_unstable();
                let ep50 = if endp.is_empty() { 0 } else { endp[endp.len() / 2] };
                let rp50 = if reader.is_empty() { 0 } else { reader[reader.len() / 2] };
                let rmean = if reader.is_empty() { 0.0 } else { reader.iter().sum::<u64>() as f64 / reader.len() as f64 };
                let mut lats: Vec<f64> = arms.iter().filter_map(|a| a["profile_ms"].as_f64()).filter(|ms| *ms > 0.0).collect();
                lats.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let lat50 = if lats.is_empty() { 0.0 } else { lats[lats.len() / 2] };
                all_lat.extend(lats);
                println!("{cat:<6} {total:>4}  {attached:>7}  {gated:>5}  {ep50:>12}  {rp50:>14}  {rmean:>15.1}  {lat50:>9.1}",
                    gated = total - attached);
                arm_json[cat] = json!({"total": total, "attached": attached, "gated": total - attached,
                    "endpoint_token_p50": ep50, "reader_token_p50": rp50, "reader_token_mean": rmean, "latency_p50_ms": lat50});
            }
            all_lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let overall_lat50 = if all_lat.is_empty() { 0.0 } else { all_lat[all_lat.len() / 2] };
            arm_json["overall_latency_p50_ms"] = json!(overall_lat50);
            report["arms"][arm] = arm_json;
            println!("overall endpoint latency p50: {overall_lat50:.1} ms\n");
        }
        // Gate-decision breakdown per core arm.
        for arm in &arm_names[1..] {
            let mut decisions = std::collections::BTreeMap::<String, usize>::new();
            for r in &rows {
                let d = r["arms"][arm]["gate_decision"].as_str().unwrap_or("none").to_string();
                *decisions.entry(d).or_default() += 1;
            }
            println!("{arm} gate decisions: {decisions:?}");
            report["arms"][arm]["gate_decisions"] = json!(decisions);
        }
        let out = ws.join(".local/m4a-devslice-report.json");
        std::fs::write(&out, serde_json::to_string_pretty(&json!({"summary": report, "rows": rows})).unwrap()).unwrap();
        println!("\nreport written to {}", out.display());
        assert_eq!(errors, 0, "server/client errors during diagnostic");
        assert_eq!(cite_checked, cite_ok, "citation resolution must be 100%");
        assert_eq!(conservation_failures, 0, "counter conservation must hold on every core response");
    }


    /// M4-B offline dev-slice diagnostic: replays the exact 304 dev-seen
    /// LoCoMo-2 questions (conv-26 + conv-30) against READ-ONLY copies of the
    /// cached consolidated stores, comparing baseline retrieval
    /// (`adaptive: false`) against the adaptive L0-L4 ladder on gold
    /// evidence-turn recall, tier distribution, latency, L4 bridging counters
    /// and citation integrity. Zero LLM calls — embedder, reranker and QA
    /// verifier are local ONNX models.
    /// Run: cargo test --release -p mem-bench --bin mem-bench m4b_devslice -- --ignored --nocapture
    #[test]
    #[ignore = "offline diagnostic over cached dev-slice stores"]
    fn m4b_devslice_offline_diagnostic() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let ws = manifest.parent().and_then(|p| p.parent()).expect("workspace root");
        let cache_dir = mem_brand::env_var("M4B_DIAG_CACHE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| ws.join(".local/m36d-cert/locomo10-cache"));
        let fixture_raw = std::fs::read_to_string(ws.join("fixtures/benchmarks/locomo10.json")).expect("locomo10 fixture");
        let fixture: Value = serde_json::from_str(&fixture_raw).expect("parse locomo10");

        let mut rows: Vec<Value> = Vec::new();
        let mut errors = 0usize;
        let mut cite_checked = 0usize;
        let mut cite_ok = 0usize;
        let mut unique_opens = 0usize;
        let mut roster = std::collections::BTreeMap::<String, usize>::new();

        for conv_id in ["conv-26", "conv-30"] {
            let entry = std::fs::read_dir(&cache_dir)
                .unwrap_or_else(|e| panic!("cache dir {}: {e}", cache_dir.display()))
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .find(|n| n.starts_with(&format!("{conv_id}-")) && n.contains(".facts-") && n.ends_with(".db"))
                .unwrap_or_else(|| panic!("no consolidated facts db cached for {conv_id}"));
            let tmp = tempfile::tempdir().unwrap();
            let copy = tmp.path().join("diag.db");
            std::fs::copy(cache_dir.join(&entry), &copy).unwrap();
            let policy = tmp.path().join("policy.json");
            std::fs::write(&policy, json!({"keys":{"owner-key":{
                "installation":"bench-owner", "projects":[conv_id], "owner":true
            }}}).to_string()).unwrap();
            let server = spawn_server(&copy, &policy);

            let conv = fixture.as_array().unwrap().iter()
                .find(|c| c["sample_id"].as_str() == Some(conv_id))
                .expect("conv in fixture");
            let body = &conv["conversation"];
            let mut max_date = String::new();
            for key in body.as_object().unwrap().keys() {
                if key.starts_with("session_") && key.ends_with("_date_time") {
                    let raw = body[key].as_str().unwrap_or("");
                    let date = crate::locomo::normalize_date(raw);
                    if max_date.is_empty() || date > max_date { max_date = date; }
                }
            }
            assert!(!max_date.is_empty(), "no session dates for {conv_id}");

            for qa in conv["qa"].as_array().unwrap() {
                let question = qa["question"].as_str().unwrap_or("");
                let category = format!("cat{}", qa["category"].as_u64().unwrap_or(0));
                *roster.entry(conv_id.to_string()).or_default() += 1;
                let evidence: Vec<String> = qa["evidence"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|e| e.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                let as_of = Some(max_date.as_str());
                let top_k = mem_core::search::plan::planned_top_k(question, 14);

                // ---- baseline arm: legacy pipeline ----
                let t = std::time::Instant::now();
                let base = search_soft_m2(&server.rest, "owner-key", question, top_k, as_of, true, false, None);
                let base_ms = t.elapsed().as_secs_f64() * 1000.0;
                if base["status"].as_str() == Some("error") { errors += 1; }

                // ---- adaptive arm: the L0-L4 ladder ----
                let t = std::time::Instant::now();
                let adap = search_soft_m2(&server.rest, "owner-key", question, top_k, as_of, true, true, None);
                let adap_ms = t.elapsed().as_secs_f64() * 1000.0;
                if adap["status"].as_str() == Some("error") { errors += 1; }

                // ---- adaptive arm capped at L3 (H17): the cross-encoder
                // ceiling without L4 graph bridging — the comparison that
                // isolates what L4 incrementally rescues. ----
                let t = std::time::Instant::now();
                let adap3 = search_soft_m2(&server.rest, "owner-key", question, top_k, as_of, true, true, Some("L3"));
                let adap3_ms = t.elapsed().as_secs_f64() * 1000.0;
                if adap3["status"].as_str() == Some("error") { errors += 1; }

                // 100% citation verification on BOTH responses through one
                // per-question cache — overlapping passages cost zero extra
                // physical opens, exactly the production accounting.
                let unique = std::cell::Cell::new(0usize);
                let mut cache = CitationCache::new(&server.rest, "owner-key", &unique);
                for resp in [&base, &adap, &adap3] {
                    let v = verify_citations(&mut cache, resp);
                    assert!(v.is_valid(), "citation verification failure for {question:?}: {v:?}");
                    cite_checked += v.references_checked;
                    cite_ok += v.references_verified;
                }
                unique_opens += unique.get();

                let recall = |resp: &Value, take: usize| -> (f64, bool) {
                    let texts: Vec<String> = resp["passages"].as_array()
                        .map(|a| a.iter().filter_map(|p| p["text"].as_str().map(String::from)).collect())
                        .unwrap_or_default();
                    if evidence.is_empty() {
                        return (1.0, true);
                    }
                    let found = evidence.iter()
                        .filter(|e| texts.iter().take(take).any(|t| t.contains(&format!("[{e}]"))))
                        .count();
                    (found as f64 / evidence.len() as f64, found == evidence.len())
                };
                let (base_recall, base_all) = recall(&base, top_k);
                let (adap_recall, adap_all) = recall(&adap, top_k);
                let (adap3_recall, adap3_all) = recall(&adap3, top_k);

                let exec = &adap["execution"];
                let exec3 = &adap3["execution"];
                rows.push(json!({
                    "conv": conv_id,
                    "category": category,
                    "question": question,
                    "baseline": { "recall": base_recall, "all": base_all, "ms": base_ms },
                    "adaptive": {
                        "recall": adap_recall, "all": adap_all, "ms": adap_ms,
                        "tier": exec["tier_executed"].as_str().unwrap_or("?"),
                        "l4_found": exec["l4_candidates_found"].as_u64().unwrap_or(0),
                        "l4_selected": exec["l4_passages_selected"].as_u64().unwrap_or(0),
                        "dense_used": exec["dense_used"].as_bool().unwrap_or(false),
                        "rerank_used": exec["rerank_used"].as_bool().unwrap_or(false),
                        "steps": exec["steps"].as_array().map(|s| s.len()).unwrap_or(0),
                    },
                    "adaptive_l3": {
                        "recall": adap3_recall, "all": adap3_all, "ms": adap3_ms,
                        "tier": exec3["tier_executed"].as_str().unwrap_or("?"),
                    },
                }));
            }
        }

        // Exact dev-slice roster integrity.
        assert_eq!(roster.get("conv-26").copied().unwrap_or(0), 199, "conv-26 roster drift: {roster:?}");
        assert_eq!(roster.get("conv-30").copied().unwrap_or(0), 105, "conv-30 roster drift: {roster:?}");
        assert_eq!(rows.len(), 304, "dev slice must be exactly 304 questions, got {}", rows.len());

        let cats = ["cat1", "cat2", "cat3", "cat4", "cat5"];
        let pct = |lats: &mut Vec<f64>, p: f64| -> f64 {
            if lats.is_empty() { return 0.0 }
            lats.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let idx = ((lats.len() - 1) as f64 * p).round() as usize;
            lats[idx]
        };

        let mut report = json!({"questions": rows.len(), "errors": errors,
            "citation_references_checked": cite_checked, "citation_references_verified": cite_ok,
            "unique_citation_opens": unique_opens, "categories": {}});
        println!("\n===== M4-B dev-slice diagnostic: baseline vs adaptive ({} questions, conv-26+conv-30) =====", rows.len());
        println!("citation references: {cite_ok}/{cite_checked} verified, unique physical opens: {unique_opens}, errors: {errors}\n");
        println!("cat    total | base_mean_recall base_all | adap_mean_recall adap_all | delta_pp");
        let mut tier_counts = std::collections::BTreeMap::<String, usize>::new();
        let mut tier_lat: std::collections::BTreeMap<String, Vec<f64>> = std::collections::BTreeMap::new();
        let mut all_base_lat: Vec<f64> = Vec::new();
        let mut all_adap_lat: Vec<f64> = Vec::new();
        let mut all_capped_lat: Vec<f64> = Vec::new();
        let mut capped_tier_counts = std::collections::BTreeMap::<String, usize>::new();
        let mut l4_found_total = 0u64;
        let mut l4_selected_total = 0u64;
        let mut l4_questions = 0usize;

        for cat in cats {
            let cat_rows: Vec<&Value> = rows.iter().filter(|r| r["category"].as_str() == Some(cat)).collect();
            let total = cat_rows.len();
            if total == 0 { continue }
            let bm: f64 = cat_rows.iter().map(|r| r["baseline"]["recall"].as_f64().unwrap_or(0.0)).sum::<f64>() / total as f64;
            let ba = cat_rows.iter().filter(|r| r["baseline"]["all"].as_bool() == Some(true)).count();
            let am: f64 = cat_rows.iter().map(|r| r["adaptive"]["recall"].as_f64().unwrap_or(0.0)).sum::<f64>() / total as f64;
            let aa = cat_rows.iter().filter(|r| r["adaptive"]["all"].as_bool() == Some(true)).count();
            let cm: f64 = cat_rows.iter().map(|r| r["adaptive_l3"]["recall"].as_f64().unwrap_or(0.0)).sum::<f64>() / total as f64;
            let ca = cat_rows.iter().filter(|r| r["adaptive_l3"]["all"].as_bool() == Some(true)).count();
            // H17: questions where full L4 recall strictly beats the capped
            // L3 arm — the incremental bridging rescue count.
            let rescued = cat_rows.iter().filter(|r| {
                r["adaptive"]["recall"].as_f64().unwrap_or(0.0) > r["adaptive_l3"]["recall"].as_f64().unwrap_or(0.0)
            }).count();
            println!("{cat:<6} {total:>4} | {bm:>15.3} {ba:>8} | {am:>15.3} {aa:>8} | {:+.1} | cappedL3 {cm:.3}/{ca} rescues {rescued}", (am - bm) * 100.0);
            report["categories"][cat] = json!({
                "total": total,
                "baseline": { "mean_evidence_recall": bm, "all_evidence_recalled": ba },
                "adaptive": { "mean_evidence_recall": am, "all_evidence_recalled": aa },
                "adaptive_l3_capped": { "mean_evidence_recall": cm, "all_evidence_recalled": ca },
                "l4_rescues_over_capped": rescued,
                "delta_pp": (am - bm) * 100.0,
            });
            for r in cat_rows {
                let tier = r["adaptive"]["tier"].as_str().unwrap_or("?").to_string();
                *tier_counts.entry(tier.clone()).or_default() += 1;
                tier_lat.entry(tier).or_default().push(r["adaptive"]["ms"].as_f64().unwrap_or(0.0));
                all_base_lat.push(r["baseline"]["ms"].as_f64().unwrap_or(0.0));
                all_adap_lat.push(r["adaptive"]["ms"].as_f64().unwrap_or(0.0));
                all_capped_lat.push(r["adaptive_l3"]["ms"].as_f64().unwrap_or(0.0));
                *capped_tier_counts.entry(r["adaptive_l3"]["tier"].as_str().unwrap_or("?").to_string()).or_default() += 1;
                let found = r["adaptive"]["l4_found"].as_u64().unwrap_or(0);
                l4_found_total += found;
                l4_selected_total += r["adaptive"]["l4_selected"].as_u64().unwrap_or(0);
                if found > 0 { l4_questions += 1; }
            }
        }

        // Per-category tier distribution.
        println!("\n--- tier distribution per category ---");
        for cat in cats {
            let cat_rows: Vec<&Value> = rows.iter().filter(|r| r["category"].as_str() == Some(cat)).collect();
            let mut dist = std::collections::BTreeMap::<String, usize>::new();
            for r in &cat_rows {
                *dist.entry(r["adaptive"]["tier"].as_str().unwrap_or("?").to_string()).or_default() += 1;
            }
            println!("{cat}: {dist:?}");
        }
        println!("overall tiers: {tier_counts:?}");

        // Latency overall and by tier.
        let bp50 = pct(&mut all_base_lat.clone(), 0.50);
        let bp95 = pct(&mut all_base_lat.clone(), 0.95);
        let ap50 = pct(&mut all_adap_lat.clone(), 0.50);
        let ap95 = pct(&mut all_adap_lat.clone(), 0.95);
        println!("\n--- passage search latency ---");
        let cp50 = pct(&mut all_capped_lat.clone(), 0.50);
        let cp95 = pct(&mut all_capped_lat.clone(), 0.95);
        let bmean = all_base_lat.iter().sum::<f64>() / all_base_lat.len().max(1) as f64;
        let amean = all_adap_lat.iter().sum::<f64>() / all_adap_lat.len().max(1) as f64;
        let cmean = all_capped_lat.iter().sum::<f64>() / all_capped_lat.len().max(1) as f64;
        println!("baseline: mean {bmean:.1} ms, p50 {bp50:.1} ms, p95 {bp95:.1} ms");
        println!("adaptive-L4: mean {amean:.1} ms, p50 {ap50:.1} ms, p95 {ap95:.1} ms");
        println!("adaptive-capped-L3: mean {cmean:.1} ms, p50 {cp50:.1} ms, p95 {cp95:.1} ms");
        println!("capped-L3 tiers: {capped_tier_counts:?}");
        let mut tier_lat_json = json!({});
        for (tier, lats) in tier_lat.iter_mut() {
            let p50 = pct(lats, 0.50);
            let p95 = pct(lats, 0.95);
            println!("tier {tier}: n {} p50 {p50:.1} ms p95 {p95:.1} ms", lats.len());
            tier_lat_json[tier] = json!({"n": lats.len(), "p50_ms": p50, "p95_ms": p95});
        }
        println!("\nL4 bridging: candidates total {l4_found_total}, selected total {l4_selected_total}, questions with bridge candidates {l4_questions}");
        report["latency"] = json!({
            "baseline": {"mean_ms": bmean, "p50_ms": bp50, "p95_ms": bp95},
            "adaptive": {"mean_ms": amean, "p50_ms": ap50, "p95_ms": ap95},
            "adaptive_l3_capped": {"mean_ms": cmean, "p50_ms": cp50, "p95_ms": cp95},
            "by_tier": tier_lat_json,
        });
        report["capped_l3_tiers"] = json!(capped_tier_counts);
        report["tiers"] = json!(tier_counts);
        report["l4"] = json!({"candidates_total": l4_found_total, "selected_total": l4_selected_total, "questions_with_candidates": l4_questions});

        let out = ws.join(".local/m4b-devslice-report.json");
        std::fs::write(&out, serde_json::to_string_pretty(&json!({"summary": report, "rows": rows})).unwrap()).unwrap();
        println!("\nreport written to {}", out.display());
        assert_eq!(errors, 0, "server/client errors during diagnostic");
        assert_eq!(cite_checked, cite_ok, "citation resolution must be 100%");
    }

}
