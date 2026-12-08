//! Optional write-time consolidator ("sleep-time / dreaming", roadmap §6):
//! strictly opt-in, WRITE-side only, a pure HTTP client over the hardened
//! tier-2 REST API. OFF by default — invoked explicitly with a target
//! project, an input source, and exactly one explicitly configured
//! processor. Every proposal is validated locally against the same contract
//! the server enforces authoritatively, and cross-project audience is
//! stripped unless explicitly allowed: an LLM hallucination can never
//! publish private memory on its own. DRY-RUN unless --apply is passed.

use crate::args::parse;
use crate::proposal::{build_batch, parse_date_unix, Record};
use crate::schema::validate_proposal_shape;
use crate::sha256::sha256_hex;
use crate::spool::write_event_atomic;
use serde_json::{json, Value};
use std::path::PathBuf;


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
        "apply", "mode", "spool", "allow-cross-project", "profile", "rpm-delay-ms",
        "session-header", "session-id", "reasoning-effort", "concurrency",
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
    let profile = parsed.get("profile").unwrap_or("coding").to_string();
    if profile != "coding" && profile != "facts" {
        eprintln!("error: --profile must be coding or facts");
        return 2;
    }
    if let Err(e) = crate::args::validate_session_flags(&parsed) {
        eprintln!("error: {e}");
        return 2;
    }
    if profile == "facts" {
        return crate::fact_extract::run_facts_profile(&parsed, &project);
    }
    let allow_cross = parsed.has("allow-cross-project");

    // Preflight output configuration BEFORE any input is read or the
    // processor is invoked: an OpenAI-compatible processor call can be
    // remote, paid and privacy-sensitive — spending it on a run that could
    // never write is worse than wasteful.
    let nonempty_env = |name: &str| std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false);
    let spool_missing = match parsed.get("spool") {
        Some(v) => v.is_empty(),
        None => !nonempty_env("GANESH_SPOOL_DIR"),
    };
    if apply && mode == "spool" && spool_missing {
        eprintln!("error: --spool or GANESH_SPOOL_DIR is required in spool mode");
        return 2;
    }
    if apply && mode == "direct" && !nonempty_env("GANESH_REST_URL") {
        eprintln!("error: GANESH_REST_URL is required in direct mode");
        return 2;
    }
    if apply && mode == "direct" && !nonempty_env("GANESH_API_KEY") {
        // An empty key is not a neutral default: the server authenticates
        // writes by key, and an unauthenticated key owns no projects — every
        // tier-2 write is necessarily rejected, so the processor call would
        // be spent on a run that could never land.
        eprintln!("error: GANESH_API_KEY is required in direct mode — writes authenticate by key and an empty key owns no projects");
        return 2;
    }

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

    let processor_out = match run_processor(&parsed, &proc_cmd, &compat_url, &project, &inputs) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: processor failed: {e}");
            return 1;
        }
    };
    let raw = processor_out.content;
    let proposal = match parse_proposal(&raw) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: processor output is not valid proposal JSON: {e}");
            return 1;
        }
    };

    if let Err(e) = validate_proposal_shape(&proposal) {
        eprintln!("error: processor output violates the proposal schema: {e}");
        return 1;
    }
    let batch = build_batch(&project, &input_digest, &proposal, allow_cross, &inputs);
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
        // Honest write-side cost accounting for benchmark harnesses. Command
        // processors do not expose token usage, so their counts are zero;
        // OpenAI-compatible endpoints often return usage and are exact here.
        "provider_calls": processor_out.calls,
        "token_usage": {
            "prompt_tokens": processor_out.prompt_tokens,
            "completion_tokens": processor_out.completion_tokens,
            "total_tokens": processor_out.prompt_tokens + processor_out.completion_tokens,
        },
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
                // The deterministic-id contract is byte-determinism of
                // processor output: same input + same output = idempotent;
                // same input + DIFFERENT output is a conflict the operator
                // must resolve, never silent overwrite or silent accretion
                // of contradicting memory.
                eprintln!("error: spool write failed for {}: {e}", rec.event_id);
                if e.contains("different payload") {
                    eprintln!("the processor produced different output for identical input — consolidation idempotency requires byte-deterministic processors (temperature 0, pinned model+prompt); inspect the conflict before clearing the spool event manually");
                }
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
    // Automation honesty: --apply chains into flush with && in the
    // documented cron usage, so a processor regression that rejects every
    // record locally must NOT exit 0 — the chain would otherwise report
    // success while writing nothing. Valid sibling records are still
    // written; the exit code is what carries the operator-visible signal.
    if !server_rejected.is_empty() {
        return 1;
    }
    if !rejected.is_empty() {
        eprintln!("error: {} of {} proposed records were rejected locally — automation must not treat this run as success", rejected.len(), batch.len());
        return 1;
    }
    0
}

fn read_inputs(parsed: &crate::args::Args) -> Result<String, String> {
    // Validate --since eagerly (before walking files) using strict calendar
    // date rules so impossible dates like 2026-02-31 always exit 2 even when
    // --source-dir is empty.
    let since_unix: Option<i64> = match parsed.get("since") {
        Some(s) => Some(parse_date_unix(s).ok_or_else(|| format!("--since must be a valid calendar date YYYY-MM-DD, got {s:?}"))?),
        None => None,
    };
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(f) = parsed.get("input") {
        files.push(PathBuf::from(f));
    } else if let Some(d) = parsed.get("source-dir") {
        // Fail-closed ingestion: directory-entry errors propagate instead of
        // vanishing through flatten(), and regular files OUTSIDE the
        // documented extension whitelist are a hard error rather than a
        // silent skip — a .json transcript export quietly omitted from a
        // "successful" consolidation is incomplete memory reporting itself
        // complete. Hidden files and subdirectories are explicit exclusions.
        let rd = std::fs::read_dir(d).map_err(|e| format!("read source-dir: {e}"))?;
        let mut entries: Vec<PathBuf> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        for ent in rd {
            let ent = ent.map_err(|e| format!("read source-dir entry in {d}: {e}"))?;
            let name = ent.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let path = ent.path();
            let ftype = ent.file_type().map_err(|e| format!("stat source-dir entry {}: {e}", path.display()))?;
            if ftype.is_dir() {
                continue;
            }
            if matches!(path.extension().and_then(|x| x.to_str()), Some("md" | "txt" | "jsonl" | "log")) {
                entries.push(path);
            } else {
                skipped.push(name);
            }
        }
        if !skipped.is_empty() {
            return Err(format!(
                "source-dir contains {} file(s) outside the supported transcript extensions (.md .txt .jsonl .log): {} — move them aside or convert them; silently skipping them would produce an incomplete consolidation reporting success",
                skipped.len(),
                skipped.join(", ")
            ));
        }
        entries.sort();
        files.extend(entries);
    }
    let mut out = String::new();
    for f in &files {
        if let Some(cutoff) = since_unix {
            // Lookback bounding keys on file mtime: transcript-internal
            // timestamps are processor concerns, not transport concerns.
            let mtime = std::fs::metadata(f).and_then(|m| m.modified()).ok();
            if let Some(mt) = mtime {
                let mt_unix = mt.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                if mt_unix < cutoff {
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

struct ProcessorOutput {
    content: String,
    prompt_tokens: u64,
    completion_tokens: u64,
    calls: u64,
}

fn run_processor(
    parsed: &crate::args::Args,
    proc_cmd: &Option<String>,
    compat_url: &Option<String>,
    project: &str,
    inputs: &str,
) -> Result<ProcessorOutput, String> {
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
            "task": "distill the transcript into grounded tier-2 evidence, checkpoints and lessons — evidence text MUST be contiguous verbatim spans copied exactly from transcript (preserving punctuation and whitespace), never paraphrase",
            "project": project,
            "transcript": inputs,
        });
        use std::io::{Read, Write};
        let input=payload.to_string();
        let mut stdin=child.stdin.take().ok_or("no stdin pipe")?;
        std::thread::spawn(move||{let _=stdin.write_all(input.as_bytes());});
        let mut stdout_pipe=child.stdout.take().ok_or("no stdout pipe")?;
        let (tx,rx)=std::sync::mpsc::channel();
        std::thread::spawn(move||{let mut v=Vec::new();let r=stdout_pipe.read_to_end(&mut v).map(|_|v);let _=tx.send(r);});
        let secs=std::env::var("GANESH_CONSOLIDATE_TIMEOUT_SECS").ok().and_then(|v|v.parse().ok()).unwrap_or(900);
        let deadline=std::time::Instant::now()+std::time::Duration::from_secs(secs);
        let status=loop{
            match child.try_wait().map_err(|e| format!("wait: {e}"))? {
                Some(x)=>break x,
                None if std::time::Instant::now()>=deadline=>{let _=child.kill();let _=child.wait();return Err(format!("processor timed out after {secs}s"))},
                None=>std::thread::sleep(std::time::Duration::from_millis(10)),
            }
        };
        let stdout=rx.recv_timeout(std::time::Duration::from_secs(2)).map_err(|e| format!("drain stdout: {e}"))?.map_err(|e| format!("read stdout: {e}"))?;
        let out=std::process::Output{status,stdout,stderr:Vec::new()};
        if !out.status.success() {
            return Err(format!("processor exited with {}", out.status));
        }
        return Ok(ProcessorOutput {
            content: String::from_utf8_lossy(&out.stdout).to_string(),
            prompt_tokens: 0,
            completion_tokens: 0,
            calls: 1,
        });
    }
    let url = compat_url.clone().unwrap();
    let model = parsed.get("model").unwrap().to_string();
    let mut req = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(std::env::var("GANESH_CONSOLIDATE_TIMEOUT_SECS").ok().and_then(|v|v.parse().ok()).unwrap_or(900))).build().post(&url)
        .set("Content-Type", "application/json")
        .set("User-Agent", "ganesh-capture/0.1");
    if let (Some(header), Some(session_id)) = (parsed.get("session-header"), parsed.get("session-id")) {
        req = req.set(header, session_id);
    }
    // Secret hygiene: the API key comes from an environment variable, never
    // CLI argv where `ps` exposes it to every process on the machine.
    if let Some(env_var) = parsed.get("api-key-env") {
        let key = std::env::var(env_var).map_err(|_| format!("env var {env_var} is not set"))?;
        req = req.set("Authorization", &format!("Bearer {key}"));
    }
    let body = openai_request_body(&model, inputs);
    let mut last=String::new();
    let mut chosen=None;
    let mut prompt_sum=0u64;
    let mut completion_sum=0u64;
    let mut calls=0u64;
    for attempt in 0..3{
        calls+=1;
        let result=req.clone().send_json(body.clone());
        let retry=matches!(&result,Err(ureq::Error::Status(c,_)) if matches!(c,429|500|502|503|504))||matches!(&result,Err(ureq::Error::Transport(_)));
        if retry{last=format!("openai-compat call: {}",result.err().unwrap());}
        else{
            let resp=result.map_err(|e|format!("openai-compat call: {e}"))?;
            let v:Value=resp.into_json().map_err(|e|format!("parse response: {e}"))?;
            prompt_sum+=v.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
            completion_sum+=v.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0);
            if let Some(content)=v["choices"][0]["message"]["content"].as_str(){
                if let Err(e)=parse_proposal(content){
                    last=format!("processor output is not valid proposal JSON after attempt {}: {e}",attempt+1);
                }else{chosen=Some(v);break}
            }else{
                let finish=v["choices"][0]["finish_reason"].as_str().unwrap_or("missing");
                let preview:String=v.to_string().chars().take(200).collect();
                last=format!("response missing choices[0].message.content; finish_reason={finish}; response={preview}");
            }
        }
        if attempt<2{std::thread::sleep(std::time::Duration::from_secs([1,3,6][attempt]))}
    }
    let v=chosen.ok_or(last)?;
    let content=v["choices"][0]["message"]["content"].as_str().unwrap();
    Ok(ProcessorOutput {
        content: content.to_string(),
        prompt_tokens: prompt_sum,
        completion_tokens: completion_sum,
        calls,
    })
}

fn openai_request_body(model: &str, inputs: &str) -> Value {
    json!({
        "model": model,
        "temperature": 0,
        "response_format": {"type": "json_object"},
        "messages": [
            {"role": "system", "content": SYSTEM_PROMPT},
            {"role": "user", "content": inputs},
        ],
    })
}

const SYSTEM_PROMPT: &str = "You distill agent work transcripts into personal-memory records. Output ONLY JSON of shape {\"evidence\":[{\"title\",\"text\",\"scope\",\"occurred_at\"}],\"checkpoints\":[{\"objective\",\"completed_work\",\"last_verified_action\",\"blocker\",\"next_step\",\"verification_status\",\"occurred_at\",\"supports_evidence_indices\":[0]}],\"lessons\":[{\"category\",\"scope\",\"use_when\",\"check_locally\",\"what_was_tried\",\"outcome\",\"verification_status\",\"audience\":[],\"occurred_at\",\"supports_evidence_indices\":[0]}]}. Rules: evidence text MUST be contiguous verbatim spans copied exactly from the transcript, preserving punctuation and whitespace — never paraphrase, because tier-1 evidence is verbatim source by definition; lesson scope MUST be non-empty: use the project or a concrete applicability label (only evidence scope may be empty); lessons use_when must start with \"Use when\"; category one of task|user|environment; verification_status one of proposed|observed|unverified; observed records must cite evidence through supports_evidence_indices; every field under 400 bytes; never include secrets or credentials; a scoped lesson can only cite evidence whose scope is empty or matches the lesson scope case-insensitively — prefer EMPTY scope on evidence because empty is universally citable; occurred_at is REQUIRED on checkpoints and recommended on lessons: set it to the date of the work described in the transcript (YYYY-MM-DD) — never to today, because honest chronology drives handoff ordering, and omit the checkpoint entirely if the transcript has no trustworthy date.";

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



fn post_record(rec: &Record) -> Result<String, String> {
    let url = crate::flush::normalize_base_url(
        &std::env::var("GANESH_REST_URL").map_err(|_| "GANESH_REST_URL is not set".to_string())?,
    );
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
            // EXACTLY the contract flush_spool enforces, through the same
            // shared helper — validate_acceptance_receipt. Direct mode has
            // no spool copy to retry from: an HTTP 202, a missing event_id
            // echo, or any other partial receipt miscounted as delivery is
            // silent memory loss with a success exit.
            let http_status = resp.status();
            let body: Value = resp.into_json().map_err(|e| format!("receipt parse: {e}"))?;
            crate::flush::validate_acceptance_receipt(http_status, &body, &rec.event_id)
        }
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_json::<Value>().unwrap_or(json!({}));
            Err(format!("http {code}: {}", body["error"].as_str().unwrap_or("")))
        }
        Err(e) => Err(format!("transport: {e}")),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_body_requests_json_object() {
        let body = openai_request_body("test-model", "transcript");
        assert_eq!(body["response_format"]["type"], json!("json_object"));
    }

    #[test]
    fn malformed_proposal_is_detected_for_retry() {
        assert!(parse_proposal("{\"evidence\": [],}").is_err());
        assert!(parse_proposal("{\"evidence\": [],\"checkpoints\": [],\"lessons\": []}").is_ok());
    }
}
