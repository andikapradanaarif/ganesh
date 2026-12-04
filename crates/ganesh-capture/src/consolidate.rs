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
    let parsed = match parse(args, &["apply", "allow-cross-project"]) {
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

fn current_unix() -> Option<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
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


/// Exact mirror of the server's valid_calendar_date (types.rs): real
/// calendar semantics — 2026-02-31 satisfies broad ranges yet never occurs.
fn valid_calendar_date(s: &str) -> bool {
    let b = s.as_bytes();
    if s.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    if !s.bytes().all(|ch| ch.is_ascii_digit() || ch == b'-') {
        return false;
    }
    let (Ok(year), Ok(month), Ok(day)) = (s[0..4].parse::<u32>(), s[5..7].parse::<u32>(), s[8..10].parse::<u32>()) else {
        return false;
    };
    if !(1..=12).contains(&month) || year == 0 {
        return false;
    }
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let dim = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=dim).contains(&day)
}

/// Exact mirror of the server's valid_occurred_at: YYYY-MM-DD calendar date
/// or strict 20-byte RFC3339 UTC (YYYY-MM-DDTHH:MM:SSZ) with real date and
/// in-range clock fields. Local validation must never accept what the
/// service would reject — accepted-locally/rejected-remotely is exactly the
/// desynchronization the consolidator exists to prevent.
fn valid_occurred_at(s: &str) -> bool {
    if valid_calendar_date(s) {
        return true;
    }
    let b = s.as_bytes();
    if b.len() != 20 || b[10] != b'T' || b[19] != b'Z' {
        return false;
    }
    if !valid_calendar_date(&s[..10]) {
        return false;
    }
    let num = |i: usize| -> Option<u32> {
        let p = &b[i..i + 2];
        if p.iter().all(|ch| ch.is_ascii_digit()) {
            Some((p[0] - b'0') as u32 * 10 + (p[1] - b'0') as u32)
        } else {
            None
        }
    };
    if b[13] != b':' || b[16] != b':' {
        return false;
    }
    match (num(11), num(14), num(17)) {
        (Some(h), Some(m), Some(sec)) => h < 24 && m < 60 && sec < 60,
        _ => false,
    }
}

fn occurred_unix(s: &str) -> Option<i64> {
    if valid_calendar_date(s) {
        // Exact server mirror (tier2/mod.rs unix_from_chronology): date-only
        // values resolve to END-OF-DAY UTC — generous for the skew bound,
        // never premature for rejection. Midnight-start here would accept
        // tomorrow's date a full day before the server does.
        return parse_date_unix(s).map(|base| base + 86399);
    }
    if valid_occurred_at(s) && s.len() == 20 {
        let base = parse_date_unix(&s[..10])?;
        let hms = s[11..13].parse::<i64>().ok()? * 3600 + s[14..16].parse::<i64>().ok()? * 60 + s[17..19].parse::<i64>().ok()?;
        return Some(base + hms);
    }
    None
}

/// Rendered-body mirror: the server caps the RENDERED text at 1200 bytes
/// (render.rs), label overhead included — raw field sums undercount.
fn render_checkpoint_body(fields: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (label, v)) in fields.iter().enumerate() {
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        if i == 0 {
            out.push_str(&format!("Objective: {v}"));
        } else {
            out.push_str(&format!("\n{label}: {v}"));
        }
    }
    out
}

fn render_lesson_body(use_when: &str, check_locally: &str, what_was_tried: &str, outcome: &str) -> String {
    format!(
        "{}\nCheck locally: {}\nWhat was tried: {}\nOutcome: {}",
        use_when.trim(),
        check_locally.trim(),
        what_was_tried.trim(),
        outcome.trim()
    )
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
    let mut ev_valid: Vec<bool> = Vec::new();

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
        // occurred_at is a REQUIRED non-default field of EvidenceSpec —
        // omitting it produces a payload the service always rejects with
        // "malformed evidence spec". Local validation must reject first.
        let occurred = ev["occurred_at"].as_str().unwrap_or("").trim().to_string();
        if occurred.is_empty() {
            reasons.push("occurred_at is required for evidence (YYYY-MM-DD or RFC3339 UTC)".into());
        } else if !valid_occurred_at(&occurred) {
            reasons.push(format!("occurred_at must be RFC3339 UTC (YYYY-MM-DDTHH:MM:SSZ) or YYYY-MM-DD, got {occurred:?}"));
        } else if let (Some(evt), Some(now)) = (occurred_unix(&occurred), current_unix()) {
            // Same future-skew bound as the service: event time may not sit
            // more than one calendar day ahead of the clock.
            if evt > now + 86400 {
                reasons.push(format!("occurred_at {occurred:?} is more than one day in the future"));
            }
        }
        let mut ev_payload = json!({
            "project": project,
            "article_id": format!("consol-{project}-{}", &input_digest[..8]),
            "title": title,
            "source_type": "consolidation",
            "scope": ev["scope"].as_str().unwrap_or(""),
            "text": text,
        });
        ev_payload["occurred_at"] = json!(occurred);
        let doc = json!({
            "event_id": event_id,
            "kind": "evidence",
            "payload": ev_payload,
            "state": "captured_locally",
            "captured_at": now_iso(),
            "attempts": 0,
        });
        ev_valid.push(reasons.is_empty());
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
            // Grounding is never silently upgraded. The server requires
            // tier-1 anchoring for observed records AND for EVERY cross-
            // project publication regardless of verification status
            // (write.rs require_grounding) — the mirror must evaluate the
            // final post-strip audience, since stripping can itself remove
            // the cross-project requirement.
            let idxs: Vec<usize> = r["supports_evidence_indices"].as_array().cloned().unwrap_or_default().iter().filter_map(|x| x.as_u64().map(|v| v as usize)).collect();
            let final_audience_nonempty = kind == "lesson" && allow_cross
                && !r["audience"].as_array().cloned().unwrap_or_default().is_empty();
            let grounding_required = vstatus == "observed" || final_audience_nonempty;
            if grounding_required && idxs.is_empty() {
                if vstatus == "observed" {
                    reasons.push("observed record must reference at least one evidence excerpt (supports_evidence_indices)".into());
                } else {
                    reasons.push(format!("ungrounded write: verification_status={vstatus} with cross-project audience requires at least one tier-1 support"));
                }
            }
            for ix in &idxs {
                if *ix >= ev_count {
                    reasons.push(format!("supports_evidence_indices references missing evidence index {ix}"));
                } else if !ev_valid.get(*ix).copied().unwrap_or(false) {
                    // A dependent on locally-rejected evidence can never
                    // become usable: the support revision will never exist,
                    // so the service classifies the failure as ordering-
                    // transient grounding and flush retries it FOREVER.
                    // Rejecting here is the only honest outcome.
                    reasons.push(format!("supporting evidence index {ix} was itself rejected — dependent cannot ground"));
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
                // Rendered body cap mirrors render_checkpoint exactly:
                // "Objective: " prefix, per-field labels, trimmed values.
                let rendered = render_checkpoint_body(&[
                    ("", r["objective"].as_str().unwrap_or("")),
                    ("Completed work", r["completed_work"].as_str().unwrap_or("")),
                    ("Last verified action", r["last_verified_action"].as_str().unwrap_or("")),
                    ("Blocker", r["blocker"].as_str().unwrap_or("")),
                    ("Next step", r["next_step"].as_str().unwrap_or("")),
                ]);
                if rendered.len() > BODY_CAP {
                    reasons.push(format!("checkpoint body {} bytes exceeds {BODY_CAP}-byte cap", rendered.len()));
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
                if r["scope"].as_str().unwrap_or("").trim().is_empty() {
                    reasons.push("scope must be non-empty (use a project or applicability label)".into());
                }
                // The server caps the RENDERED body (label overhead and
                // trimming included), not the raw field sum — mirroring the
                // raw sum would accept payloads the service rejects.
                let rendered = render_lesson_body(
                    r["use_when"].as_str().unwrap_or(""),
                    r["check_locally"].as_str().unwrap_or(""),
                    r["what_was_tried"].as_str().unwrap_or(""),
                    r["outcome"].as_str().unwrap_or(""),
                );
                if rendered.len() > BODY_CAP {
                    reasons.push(format!("lesson body {} bytes exceeds {BODY_CAP}-byte cap", rendered.len()));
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
