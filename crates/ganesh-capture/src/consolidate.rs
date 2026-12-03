//! Optional write-time consolidator ("sleep-time / dreaming", roadmap §6):
//! strictly opt-in, WRITE-side only, a pure HTTP client over the hardened
//! tier-2 REST API. OFF by default — invoked explicitly with a target
//! project, an input source, and exactly one explicitly configured
//! processor. Every proposal is validated locally against the same contract
//! the server enforces authoritatively, and cross-project audience is
//! stripped unless explicitly allowed: an LLM hallucination can never
//! publish private memory on its own. DRY-RUN unless --apply is passed.

use crate::args::parse;
use crate::sha256::sha256_hex;
use crate::spool::{now_iso, valid_event_id, write_event_atomic};
use serde_json::{json, Value};
use std::path::PathBuf;

const FIELD_CAP: usize = 400;
const BODY_CAP: usize = 1200;
const VALID_STATUSES: [&str; 3] = ["observed", "proposed", "unverified"];
const VALID_CATEGORIES: [&str; 3] = ["task", "user", "environment"];

pub(crate) fn consolidate_cmd(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let known = [
        "project", "source-dir", "input", "since", "processor-cmd", "openai-compat-url", "model", "api-key-env",
        "apply", "mode", "spool", "allow-cross-project",
    ];
    for flag in parsed.map.keys() {
        if !known.contains(&flag.as_str()) {
            eprintln!("error: unknown flag --{flag} for consolidate");
            return 2;
        }
    }
    // Required explicit opt-ins — fail closed with exit 2 on any ambiguity.
    let project = match parsed.need("project") {
        Ok(p) => p.to_string(),
        Err(e) => {
            eprintln!("error: {e} — consolidation never defaults to wildcard/all-projects");
            return 2;
        }
    };
    let has_input = parsed.has("input");
    let has_sourcedir = parsed.has("source-dir");
    if has_input == has_sourcedir {
        eprintln!("error: exactly one of --input <file> or --source-dir <dir> is required");
        return 2;
    }
    let proc_cmd = parsed.get("processor-cmd").map(str::to_string);
    let compat_url = parsed.get("openai-compat-url").map(str::to_string);
    if proc_cmd.is_some() == compat_url.is_some() {
        eprintln!("error: exactly one processor is required: --processor-cmd <cmd> OR --openai-compat-url <url> --model <name>");
        return 2;
    }
    if compat_url.is_some() && !parsed.has("model") {
        eprintln!("error: --openai-compat-url requires --model <name>");
        return 2;
    }
    let apply = parsed.has("apply");
    let mode = parsed.get("mode").unwrap_or("spool").to_string();
    if mode != "spool" && mode != "direct" {
        eprintln!("error: --mode must be spool or direct");
        return 2;
    }
    let allow_cross = parsed.has("allow-cross-project");

    let inputs = match read_inputs(&parsed) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    if inputs.trim().is_empty() {
        eprintln!("error: no input content to consolidate");
        return 2;
    }
    let input_digest = sha256_hex(inputs.as_bytes());

    let raw = match run_processor(&parsed, &proc_cmd, &compat_url, &project, &inputs) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: processor failed: {e}");
            return 1;
        }
    };
    let proposal = match parse_proposal(&raw) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: processor output is not valid proposal JSON: {e}");
            return 1;
        }
    };

    let batch = build_batch(&project, &input_digest, &proposal, allow_cross);
    let validated = batch.iter().filter(|r| r.rejection.is_none()).count();
    let rejected: Vec<Value> = batch
        .iter()
        .filter(|r| r.rejection.is_some())
        .map(|r| json!({"kind": r.kind, "index": r.index, "reasons": r.rejection}))
        .collect();

    let mut report = json!({
        "dry_run": !apply,
        "project": project,
        "input_digest": input_digest,
        "proposed": batch.len(),
        "validated": validated,
        "rejected_locally": rejected,
    });

    if !apply {
        report["proposals"] = json!(batch.iter().map(|r| r.doc.clone()).collect::<Vec<_>>());
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
        println!("dry-run: nothing written — re-run with --apply to consolidate");
        return 0;
    }

    let (mut spooled, mut accepted, mut already, mut server_rejected) = (0usize, 0usize, 0usize, Vec::new());
    for rec in batch.iter().filter(|r| r.rejection.is_none()) {
        if mode == "spool" {
            let spool = match parsed.get("spool").map(PathBuf::from).or_else(|| std::env::var("GANESH_SPOOL_DIR").ok().map(PathBuf::from)) {
                Some(s) => s,
                None => {
                    eprintln!("error: --spool or GANESH_SPOOL_DIR is required in spool mode");
                    return 2;
                }
            };
            if let Err(e) = write_event_atomic(&spool, &rec.event_id, &rec.doc) {
                eprintln!("error: spool write failed for {}: {e}", rec.event_id);
                return 1;
            }
            spooled += 1;
        } else {
            match post_record(rec) {
                Ok(status) => {
                    if status == "accepted" {
                        accepted += 1;
                    } else {
                        already += 1;
                    }
                }
                Err(e) => server_rejected.push(json!({"kind": rec.kind, "event_id": rec.event_id, "error": e})),
            }
        }
    }
    if mode == "spool" {
        report["spooled"] = json!(spooled);
    } else {
        report["accepted"] = json!(accepted);
        report["already_accepted"] = json!(already);
        report["rejected_by_server"] = json!(server_rejected);
    }
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    if !server_rejected.is_empty() {
        return 1;
    }
    0
}

struct Record {
    kind: String,
    index: usize,
    event_id: String,
    doc: Value,
    rejection: Option<Vec<String>>,
}

fn read_inputs(parsed: &crate::args::Args) -> Result<String, String> {
    let since = parsed.get("since").map(str::to_string);
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(f) = parsed.get("input") {
        files.push(PathBuf::from(f));
    } else if let Some(d) = parsed.get("source-dir") {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(d)
            .map_err(|e| format!("read source-dir: {e}"))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| matches!(p.extension().and_then(|x| x.to_str()), Some("md" | "txt" | "jsonl" | "log")))
            .collect();
        entries.sort();
        files.extend(entries);
    }
    let mut out = String::new();
    for f in &files {
        if let Some(s) = &since {
            // Lookback bounding keys on file mtime: transcript-internal
            // timestamps are processor concerns, not transport concerns.
            let mtime = std::fs::metadata(f).and_then(|m| m.modified()).ok();
            if let Some(mt) = mtime {
                let since_unix = parse_date_unix(s).ok_or_else(|| format!("--since must be YYYY-MM-DD, got {s:?}"))?;
                let mt_unix = mt.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                if mt_unix < since_unix {
                    continue;
                }
            }
        }
        let content = std::fs::read_to_string(f).map_err(|e| format!("read {}: {e}", f.display()))?;
        out.push_str(&format!("\n\n=== {} ===\n", f.display()));
        out.push_str(&content);
    }
    Ok(out)
}

fn parse_date_unix(s: &str) -> Option<i64> {
    let parts: Vec<i64> = s.split('-').filter_map(|p| p.parse().ok()).collect();
    if parts.len() != 3 {
        return None;
    }
    let (y, m, d) = (parts[0], parts[1], parts[2]);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Days-from-civil (Howard Hinnant) — no chrono dependency needed.
    let yy = if m <= 2 { y - 1 } else { y };
    let era = if yy >= 0 { yy } else { yy - 399 } / 400;
    let yoe = yy - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146097 + doe - 719468) * 86400)
}

fn run_processor(
    parsed: &crate::args::Args,
    proc_cmd: &Option<String>,
    compat_url: &Option<String>,
    project: &str,
    inputs: &str,
) -> Result<String, String> {
    if let Some(cmd) = proc_cmd {
        // stdin/stdout JSON contract: the processor receives project context
        // plus transcript on stdin and emits the proposal document on stdout.
        // Whitespace-split invocation — no shell, so no shell injection.
        let mut parts = cmd.split_whitespace();
        let program = parts.next().ok_or("empty --processor-cmd")?;
        let mut child = std::process::Command::new(program)
            .args(parts)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .map_err(|e| format!("spawn {program}: {e}"))?;
        let payload = json!({
            "task": "distill the transcript into grounded tier-2 evidence, checkpoints and lessons",
            "project": project,
            "transcript": inputs,
        });
        {
            use std::io::Write;
            let mut stdin = child.stdin.take().ok_or("no stdin pipe")?;
            stdin.write_all(payload.to_string().as_bytes()).map_err(|e| format!("write stdin: {e}"))?;
        }
        let out = child.wait_with_output().map_err(|e| format!("wait: {e}"))?;
        if !out.status.success() {
            return Err(format!("processor exited with {}", out.status));
        }
        return Ok(String::from_utf8_lossy(&out.stdout).to_string());
    }
    let url = compat_url.clone().unwrap();
    let model = parsed.get("model").unwrap().to_string();
    let mut req = ureq::post(&url).set("Content-Type", "application/json");
    // Secret hygiene: the API key comes from an environment variable, never
    // CLI argv where `ps` exposes it to every process on the machine.
    if let Some(env_var) = parsed.get("api-key-env") {
        let key = std::env::var(env_var).map_err(|_| format!("env var {env_var} is not set"))?;
        req = req.set("Authorization", &format!("Bearer {key}"));
    }
    let body = json!({
        "model": model,
        "temperature": 0,
        "messages": [
            {"role": "system", "content": SYSTEM_PROMPT},
            {"role": "user", "content": inputs},
        ],
    });
    let resp = req.send_json(body).map_err(|e| format!("openai-compat call: {e}"))?;
    let v: Value = resp.into_json().map_err(|e| format!("parse response: {e}"))?;
    let content = v["choices"][0]["message"]["content"]
        .as_str()
        .ok_or("response missing choices[0].message.content")?;
    Ok(content.to_string())
}

const SYSTEM_PROMPT: &str = "You distill agent work transcripts into personal-memory records. Output ONLY JSON of shape {\"evidence\":[{\"title\",\"text\",\"scope\",\"occurred_at\"}],\"checkpoints\":[{\"objective\",\"completed_work\",\"last_verified_action\",\"blocker\",\"next_step\",\"verification_status\",\"supports_evidence_indices\":[0]}],\"lessons\":[{\"category\",\"scope\",\"use_when\",\"check_locally\",\"what_was_tried\",\"outcome\",\"verification_status\",\"audience\":[],\"supports_evidence_indices\":[0]}]}. Rules: lessons use_when must start with \"Use when\"; category one of task|user|environment; verification_status one of proposed|observed|unverified; observed records must cite evidence through supports_evidence_indices; every field under 400 bytes; never include secrets or credentials.";

fn parse_proposal(raw: &str) -> Result<Value, String> {
    // Tolerate markdown fences around the JSON document — local models love
    // them — but nothing else.
    let trimmed = raw.trim();
    let inner = if trimmed.starts_with("```") {
        let body = trimmed.trim_start_matches("```json").trim_start_matches("```");
        body.rsplitn(2, "```").last().unwrap_or(body).trim()
    } else {
        trimmed
    };
    serde_json::from_str(inner).map_err(|e| format!("{e}"))
}

fn validate_len(name: &str, v: &str, cap: usize, reasons: &mut Vec<String>) {
    if v.trim().is_empty() {
        reasons.push(format!("{name} must be non-empty"));
    }
    if v.len() > cap {
        reasons.push(format!("{name} {} bytes exceeds {cap}-byte cap", v.len()));
    }
}

fn evidence_revision(project: &str, event_id: &str) -> String {
    // Client-computable mirror of the server's composed_id — supports
    // reference the revision the evidence write will commit as.
    format!("ev-{}-{project}-{event_id}", project.len())
}

fn build_batch(project: &str, input_digest: &str, proposal: &Value, allow_cross: bool) -> Vec<Record> {
    let mut out = Vec::new();
    let ev_count = proposal["evidence"].as_array().map(|a| a.len()).unwrap_or(0);
    let mut ev_ids: Vec<String> = Vec::new();

    for (i, ev) in proposal["evidence"].as_array().cloned().unwrap_or_default().iter().enumerate() {
        let event_id = derive_id(project, input_digest, "evidence", i);
        ev_ids.push(event_id.clone());
        let mut reasons = Vec::new();
        let title = ev["title"].as_str().unwrap_or("").to_string();
        let text = ev["text"].as_str().unwrap_or("").to_string();
        validate_len("title", &title, FIELD_CAP, &mut reasons);
        if text.trim().is_empty() {
            reasons.push("text must be non-empty".into());
        }
        let occurred = ev["occurred_at"].as_str().unwrap_or("").to_string();
        if !occurred.is_empty() && parse_date_unix(&occurred[..10.min(occurred.len())]).is_none() {
            reasons.push(format!("occurred_at must be YYYY-MM-DD or RFC3339, got {occurred:?}"));
        }
        // occurred_at is omitted when the processor does not supply one —
        // the service stamps acceptance time. A wall-clock here would make
        // re-runs on later days byte-different payloads, turning the
        // idempotent replay into a spurious conflict.
        let mut ev_payload = json!({
            "project": project,
            "article_id": format!("consol-{project}-{}", &input_digest[..8]),
            "title": title,
            "source_type": "consolidation",
            "scope": ev["scope"].as_str().unwrap_or(""),
            "text": text,
        });
        if !occurred.is_empty() {
            ev_payload["occurred_at"] = json!(occurred);
        }
        let doc = json!({
            "event_id": event_id,
            "kind": "evidence",
            "payload": ev_payload,
            "state": "captured_locally",
            "captured_at": now_iso(),
            "attempts": 0,
        });
        out.push(Record { kind: "evidence".into(), index: i, event_id, doc, rejection: if reasons.is_empty() { None } else { Some(reasons) } });
    }

    for (kind, specs) in [("checkpoint", &proposal["checkpoints"]), ("lesson", &proposal["lessons"])] {
        for (i, r) in specs.as_array().cloned().unwrap_or_default().iter().enumerate() {
            let event_id = derive_id(project, input_digest, kind, i);
            let mut reasons = Vec::new();
            let vstatus = r["verification_status"].as_str().unwrap_or("");
            if !VALID_STATUSES.contains(&vstatus) {
                reasons.push(format!("verification_status must be one of {}", VALID_STATUSES.join("|")));
            }
            // Grounding is never silently upgraded: observed REQUIRES at
            // least one valid evidence reference from the same batch.
            let idxs: Vec<usize> = r["supports_evidence_indices"].as_array().cloned().unwrap_or_default().iter().filter_map(|x| x.as_u64().map(|v| v as usize)).collect();
            if vstatus == "observed" && idxs.is_empty() {
                reasons.push("observed record must reference at least one evidence excerpt (supports_evidence_indices)".into());
            }
            for ix in &idxs {
                if *ix >= ev_count {
                    reasons.push(format!("supports_evidence_indices references missing evidence index {ix}"));
                }
            }
            let supports: Vec<String> = idxs.iter().filter(|ix| **ix < ev_count).map(|ix| evidence_revision(project, &ev_ids[*ix])).collect();
            // Deterministic idempotency demands byte-stable payloads:
            // occurred_at is deliberately omitted so the service stamps the
            // acceptance time — a wall-clock here would make every re-run a
            // different payload and defeat spool+service dedupe. The
            // consolidation record honestly occurred when consolidated.
            let mut payload = json!({
                "project": project,
                "verification_status": vstatus,
                "supports": supports,
            });
            if kind == "checkpoint" {
                for f in ["objective", "completed_work", "last_verified_action", "blocker", "next_step"] {
                    let v = r[f].as_str().unwrap_or("");
                    if f == "objective" {
                        validate_len(f, v, FIELD_CAP, &mut reasons);
                    } else if v.len() > FIELD_CAP {
                        reasons.push(format!("{f} {} bytes exceeds {FIELD_CAP}-byte cap", v.len()));
                    }
                    if !v.is_empty() {
                        payload[f] = json!(v);
                    }
                }
            } else {
                let category = r["category"].as_str().unwrap_or("");
                if !VALID_CATEGORIES.contains(&category) {
                    reasons.push(format!("category must be one of {}", VALID_CATEGORIES.join("|")));
                }
                // The imperative-trigger rule mirrors the server's exactly
                // (write.rs: starts_with "use when") — local validation never
                // accepts what the server would reject.
                let use_when = r["use_when"].as_str().unwrap_or("");
                if use_when.trim().is_empty() || !use_when.trim().to_ascii_lowercase().starts_with("use when") {
                    reasons.push("use_when must be a non-empty imperative trigger of the form \"Use when...\"".into());
                }
                for f in ["use_when", "check_locally", "what_was_tried", "outcome"] {
                    validate_len(f, r[f].as_str().unwrap_or(""), FIELD_CAP, &mut reasons);
                }
                let body_len: usize = ["use_when", "check_locally", "what_was_tried", "outcome"].iter().map(|f| r[f].as_str().unwrap_or("").len()).sum();
                if body_len > BODY_CAP {
                    reasons.push(format!("lesson body {body_len} bytes exceeds {BODY_CAP}-byte cap"));
                }
                // Cross-project exfiltration guard: unless the operator
                // explicitly passed --allow-cross-project, any processor-
                // proposed audience is stripped — an LLM hallucination can
                // never publish private memory to another project.
                let audience: Vec<String> = if allow_cross {
                    r["audience"].as_array().cloned().unwrap_or_default().iter().filter_map(|x| x.as_str().map(str::to_string)).collect()
                } else {
                    vec![]
                };
                payload["category"] = json!(category);
                payload["scope"] = json!(r["scope"].as_str().unwrap_or(""));
                payload["use_when"] = json!(use_when);
                payload["check_locally"] = json!(r["check_locally"].as_str().unwrap_or(""));
                payload["what_was_tried"] = json!(r["what_was_tried"].as_str().unwrap_or(""));
                payload["outcome"] = json!(r["outcome"].as_str().unwrap_or(""));
                payload["audience"] = json!(audience);
            }
            let doc = json!({
                "event_id": event_id,
                "kind": kind,
                "payload": payload,
                "state": "captured_locally",
                "captured_at": now_iso(),
                "attempts": 0,
            });
            out.push(Record { kind: kind.into(), index: i, event_id, doc, rejection: if reasons.is_empty() { None } else { Some(reasons) } });
        }
    }
    out
}

fn derive_id(project: &str, input_digest: &str, kind: &str, index: usize) -> String {
    // Deterministic idempotency: re-running consolidate on the same input
    // derives the same event ids, so the service's own idempotent acceptance
    // dedupes everything — zero duplicate memories.
    let h = sha256_hex(format!("{project}{input_digest}{kind}{index}").as_bytes());
    let id = format!("cn{}-{}", &kind[..1], &h[..24]);
    debug_assert!(valid_event_id(&id));
    id
}


fn post_record(rec: &Record) -> Result<String, String> {
    let url = std::env::var("GANESH_REST_URL").map_err(|_| "GANESH_REST_URL is not set".to_string())?;
    let key = std::env::var("GANESH_API_KEY").unwrap_or_default();
    let path = match rec.kind.as_str() {
        "evidence" => "/v1/evidence",
        "checkpoint" => "/v1/checkpoints",
        "lesson" => "/v1/lessons",
        _ => return Err(format!("unknown kind {}", rec.kind)),
    };
    let mut payload = rec.doc["payload"].clone();
    payload["event_id"] = json!(rec.event_id);
    let mut req = ureq::post(&format!("{url}{path}"));
    if !key.is_empty() {
        req = req.set("X-Ganesh-Key", &key);
    }
    match req.send_json(payload) {
        Ok(resp) => {
            let body: Value = resp.into_json().map_err(|e| format!("receipt parse: {e}"))?;
            Ok(body["status"].as_str().unwrap_or("").to_string())
        }
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_json::<Value>().unwrap_or(json!({}));
            Err(format!("http {code}: {}", body["error"].as_str().unwrap_or("")))
        }
        Err(e) => Err(format!("transport: {e}")),
    }
}
