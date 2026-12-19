//! Bounded per-session fact extraction profile. The processor sees exactly
//! one structured session at a time; Rust performs deterministic verbatim
//! span grounding before any durable fact write is attempted.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_FACT_EXTRACT_TIMEOUT_SECS: u64 = 300;

const VALID_FACT_TAGS: &[&str] = &[
    "exercise", "food", "travel", "hobbies", "art", "events", "family", "friends", "work", "career",
    "purchases", "books_media", "health", "music", "preferences", "beliefs", "pets", "residence", "tools",
    "plans", "assistant_ref",
];

const SINGLE_PREDICATES: &[&str] = &[
    "current_residence", "current_employer", "current_role", "current_job_title", "primary_role",
    "relationship_status", "marital_status", "hometown", "birth_date", "birthday", "age",
    "current_location", "current_status", "current_plan", "approval_policy", "deployment_mode",
];

fn ontology_slot_cardinality(predicate: &str) -> &'static str {
    if SINGLE_PREDICATES.contains(&predicate)
        || predicate.starts_with("current_")
        || predicate.starts_with("primary_")
        || predicate.starts_with("favorite_")
        || predicate.starts_with("favourite_")
        || predicate.starts_with("latest_")
    {
        "single"
    } else {
        "multi"
    }
}

/// Episodic event predicates: each dated occurrence is a distinct countable
/// memory. Re-asserting the SAME event date reinforces one occurrence, but a
/// different date is a new episode, never a merge. All other multi predicates
/// are durable memberships (preferences, roles, traits, tools) that keep
/// cross-date reinforcement.
const EPISODIC_PREDICATES: &[&str] = &[
    "visited", "visited_place", "attended", "attended_event", "bought", "bought_item", "purchased",
    "did_activity", "created", "made_item", "gifted", "read_book", "watched", "ate", "met",
    "moved_to", "traveled_to", "ran", "performed", "completed", "started", "finished",
];

fn fact_semantics_for(predicate: &str, slot_cardinality: &str) -> &'static str {
    if slot_cardinality == "single" {
        "state"
    } else if EPISODIC_PREDICATES.contains(&predicate) {
        "episode"
    } else {
        "membership"
    }
}

fn default_semantics_for_cardinality(slot_cardinality: &str) -> &'static str {
    if slot_cardinality == "single" {
        "state"
    } else {
        "membership"
    }
}

use crate::sha256::sha256_hex;

#[derive(Debug, Clone)]
struct SessionInput {
    session_id: String,
    occurred_at: String,
    passages: Vec<(String, String)>,
}

#[derive(Debug)]
struct ExtractedFact {
    fact: Value,
}

/// Typed processor failure carrying the exact provider usage accumulated
/// before the failure. Cost transparency is unconditional: a session whose
/// extraction retries all fail still consumed real provider calls and tokens,
/// and discarding them would make failure-heavy consolidation batches look
/// cheaper than they were — the exact mis-accounting F10 documented.
#[derive(Debug)]
struct ProcessorError {
    message: String,
    calls: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
}

impl ProcessorError {
    fn zero(message: String) -> Self {
        ProcessorError { message, calls: 0, prompt_tokens: 0, completion_tokens: 0 }
    }
}

impl std::fmt::Display for ProcessorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

type ProcessorResult = Result<(String,u64,u64,u64), ProcessorError>;

#[derive(Default)]
struct Totals {
    sessions_attempted: u64,
    sessions_failed: u64,
    proposed: u64,
    locally_valid: u64,
    locally_rejected: u64,
    inserted: u64,
    merged: u64,
    already_present: u64,
    server_rejected: u64,
    provider_calls: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
}

fn valid_date(s: &str) -> bool {
    if s.len() != 10 || s.as_bytes()[4] != b'-' || s.as_bytes()[7] != b'-' { return false; }
    let Ok(y) = s[0..4].parse::<i32>() else { return false };
    let Ok(m) = s[5..7].parse::<u32>() else { return false };
    let Ok(d) = s[8..10].parse::<u32>() else { return false };
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let max = match m { 1|3|5|7|8|10|12 => 31, 4|6|9|11 => 30, 2 if leap => 29, 2 => 28, _ => return false };
    d >= 1 && d <= max
}

fn valid_entity_kind(s: &str) -> bool {
    matches!(s, "person"|"project"|"org"|"place"|"tool"|"topic"|"other")
}

fn valid_predicate(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && s.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && !s.starts_with('_')
        && !s.ends_with('_')
        && !s.contains("__")
}

fn parse_session(content: &str, label: &str) -> Result<SessionInput, String> {
    let v: Value = serde_json::from_str(content).map_err(|e| format!("{label}: invalid session JSON: {e}"))?;
    let session_id = v["session_id"].as_str().unwrap_or("").trim().to_string();
    if session_id.is_empty() { return Err(format!("{label}: session_id must be non-empty")); }
    let occurred_at = v["occurred_at"].as_str().unwrap_or("").get(..10).unwrap_or("").to_string();
    if !valid_date(&occurred_at) { return Err(format!("{label}: occurred_at must be YYYY-MM-DD or RFC3339 with a valid date")); }
    let mut passages = Vec::new();
    for p in v["passages"].as_array().ok_or_else(|| format!("{label}: passages must be an array"))? {
        let pid = p["passage_id"].as_str().unwrap_or("").to_string();
        let text = p["text"].as_str().unwrap_or("").to_string();
        if pid.is_empty() || text.is_empty() { return Err(format!("{label}: every passage requires non-empty passage_id and text")); }
        passages.push((pid, text));
    }
    if passages.is_empty() { return Err(format!("{label}: passages must be non-empty")); }
    Ok(SessionInput { session_id, occurred_at, passages })
}

fn load_sessions(parsed: &crate::args::Args) -> Result<Vec<SessionInput>, String> {
    let mut files = Vec::new();
    if let Some(f) = parsed.get("input") {
        files.push(PathBuf::from(f));
    } else {
        let d = Path::new(parsed.get("source-dir").unwrap());
        for ent in std::fs::read_dir(d).map_err(|e| format!("read source-dir: {e}"))? {
            let ent = ent.map_err(|e| format!("read source-dir entry: {e}"))?;
            let name = ent.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || ent.path().is_dir() { continue; }
            if ent.path().extension().and_then(|x| x.to_str()) != Some("json") {
                return Err(format!("facts profile source-dir accepts only .json session files; found {name}"));
            }
            files.push(ent.path());
        }
        files.sort();
    }
    if files.is_empty() { return Err("no session .json files found".into()); }
    let mut out = Vec::new();
    for f in files {
        let content = std::fs::read_to_string(&f).map_err(|e| format!("read {}: {e}", f.display()))?;
        out.push(parse_session(&content, &f.display().to_string())?);
    }
    Ok(out)
}

fn extraction_prompt(session: &SessionInput) -> String {
    let passages: Vec<Value> = session.passages.iter().map(|(passage_id,text)| json!({"passage_id":passage_id,"text":text})).collect();
    json!({
        "task": "Extract concise durable fact tuples for long-term memory. Every quote MUST be copied exactly and contiguously from its referenced passage; never paraphrase. Resolve relative dates against occurred_at. Return only JSON matching the requested schema.",
        "extraction_rules": [
            "Keep canonical person/actor names as subject; do not fragment possessive descriptions into separate people. Use User for first-person user statements in user/assistant dialogue.",
            "For multi-slot episodic facts, write self-contained concise object_text preserving concrete specifics: what, where, with whom, why, item/title/brand/number/date.",
            "Extract every distinct concrete place visited, activity/hobby/sport, event attended, item bought/made/gifted, book/music/media item, symbol/value, tool/gear/software preference, career/business action, and plan/goal.",
            "In user-assistant dialogues, also extract concrete assistant-supplied reference facts such as recommended venues, resources, schedule entries, named items, colors, or attributes under the relevant topic/entity with tag assistant_ref. Assistant-supplied recommendations MUST NEVER use subject User with active predicate recommended. Use either subject Assistant + predicate recommended (naming User or the topic in object_text) or passive subject User + predicate was_recommended; both carry tag assistant_ref.",
            "Prefer clean reusable predicates such as visited, did_activity, attended_event, bought_item, created, read_book, uses_tool, prefers, lives_in, works_at, plans, and recommended rather than one-off verbose verb phrases.",
            "Use slot_cardinality single only for relations with a true uniqueness constraint on the current/intrinsic slot: current_residence, current_employer, current_role, current_job_title, primary_role, relationship_status, marital_status, hometown, birth_date, birthday, age, approval_policy, deployment_mode, or current_/primary_/favorite_/favourite_/latest_ predicates. Historical or date-ranged jobs, roles, residences and moves are multi: use works_at/worked_at/lived_in/moved_to/role rather than swallowing concurrent or sequential episodes. Use multi for episodic events, lists, experiences, preferences, recommendations, tools, plans, activities, purchases, pets, relationships, and every other repeatable relation. Explicitly capture relationship/marital status, distinct concrete activities/hobbies/sports, books/media, purchases, and personal symbols/values.",
            "Tags are optional but important semantic bridges: choose only applicable lowercase snake_case concepts from exercise, food, travel, hobbies, art, events, family, friends, work, career, purchases, books_media, health, music, preferences, beliefs, pets, residence, tools, plans, assistant_ref."
        ],
        "schema": {"facts":[{"subject":"string","subject_aliases":["string"],"entity_kind":"person|project|org|place|tool|topic|other","predicate":"snake_case_verb_phrase","object_text":"concise canonical value","object_entity":"optional string or null","slot_cardinality":"single|multi","valid_from":"YYYY-MM-DD","tags":["optional semantic concept"],"passage_id":"exact passage_id from input","quote":"exact verbatim substring copied from that passage","extra_quotes":[{"passage_id":"optional exact passage_id","quote":"optional exact verbatim substring"}]}]},
        "session_id": session.session_id,
        "occurred_at": session.occurred_at,
        "passages": passages,
    }).to_string()
}

fn normalize_extracted_tag(raw: &str) -> String {
    let mut tag = String::new();
    let mut last_us = false;
    for c in raw.trim().chars() {
        if c.is_ascii_uppercase() && tag.chars().last().is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit()) {
            tag.push('_');
            last_us = false;
        }
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            tag.push(c);
            last_us = false;
        } else if !last_us && !tag.is_empty() {
            tag.push('_');
            last_us = true;
        }
    }
    while tag.ends_with('_') { tag.pop(); }
    while tag.starts_with('_') { tag.remove(0); }
    tag
}

fn strip_fence(raw: &str) -> String {
    let mut t = raw.trim();
    if let Some(x) = t.strip_prefix("```json") { t = x.trim_start(); }
    else if let Some(x) = t.strip_prefix("```") { t = x.trim_start(); }
    if let Some(x) = t.strip_suffix("```") { t = x.trim_end(); }
    t.trim().to_string()
}

fn retry_delay_ms(resp: Option<&ureq::Response>, attempt: usize) -> u64 {
    if let Some(r) = resp {
        if let Some(v) = r.header("Retry-After") {
            if let Ok(secs) = v.parse::<u64>() { return secs.saturating_mul(1000); }
        }
    }
    [1000, 3000, 6000][attempt.min(2)]
}

fn command_processor(cmd: &str, session: &SessionInput) -> ProcessorResult {
    let mut parts = cmd.split_whitespace();
    let program = parts.next().ok_or_else(|| ProcessorError::zero("empty --processor-cmd".to_string()))?;
    let mut child = std::process::Command::new(program).args(parts)
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit()).spawn().map_err(|e| ProcessorError::zero(format!("spawn {program}: {e}")))?;
    let payload = json!({"task":"extract fact tuples for one session","session_id":session.session_id,"occurred_at":session.occurred_at,"passages":session.passages.iter().map(|(passage_id,text)|json!({"passage_id":passage_id,"text":text})).collect::<Vec<_>>()});
    let mut stdin = child.stdin.take().ok_or_else(|| ProcessorError { message: "missing stdin".to_string(), calls: 1, prompt_tokens: 0, completion_tokens: 0 })?;
    let input = payload.to_string();
    std::thread::spawn(move || { let _ = stdin.write_all(input.as_bytes()); });
    let mut stdout_pipe = child.stdout.take().ok_or_else(|| ProcessorError { message: "missing stdout".to_string(), calls: 1, prompt_tokens: 0, completion_tokens: 0 })?;
    let (tx,rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || { let mut v=Vec::new(); let r=stdout_pipe.read_to_end(&mut v).map(|_|v); let _=tx.send(r); });
    let secs = mem_brand::env_var("FACT_EXTRACT_TIMEOUT_SECS").ok().and_then(|v|v.parse().ok()).unwrap_or(DEFAULT_FACT_EXTRACT_TIMEOUT_SECS);
    let deadline = std::time::Instant::now()+Duration::from_secs(secs);
    let status = loop {
        match child.try_wait().map_err(|e| ProcessorError { message: format!("wait processor: {e}"), calls: 1, prompt_tokens: 0, completion_tokens: 0 })? {
            Some(s)=>break s,
            None if std::time::Instant::now()>=deadline=>{let _=child.kill();let _=child.wait();return Err(ProcessorError { message: format!("processor timed out after {secs}s"), calls: 1, prompt_tokens: 0, completion_tokens: 0 })},
            None=>std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let bytes = rx.recv_timeout(Duration::from_secs(2))
        .map_err(|e| ProcessorError { message: format!("drain stdout: {e}"), calls: 1, prompt_tokens: 0, completion_tokens: 0 })?
        .map_err(|e| ProcessorError { message: format!("read stdout: {e}"), calls: 1, prompt_tokens: 0, completion_tokens: 0 })?;
    if !status.success() { return Err(ProcessorError { message: format!("processor exited with {status}"), calls: 1, prompt_tokens: 0, completion_tokens: 0 }); }
    Ok((String::from_utf8_lossy(&bytes).to_string(),1,0,0))
}

fn openai_processor(parsed: &crate::args::Args, url: &str, session: &SessionInput) -> ProcessorResult {
    let model = parsed.get("model").unwrap().to_string();
    let key = parsed.get("api-key-env").map(|name| std::env::var(name).map_err(|_| format!("env var {name} is not set"))).transpose().map_err(ProcessorError::zero)?;
    let make_body = |with_format: bool, with_effort: bool, temperature: f64| {
        let mut b = json!({"model":model,"messages":[
            {"role":"system","content":"You extract only verbatim-grounded durable facts. Return strict JSON."},
            {"role":"user","content":extraction_prompt(session)}
        ],"temperature":temperature});
        if with_format { b["response_format"] = json!({"type":"json_object"}); }
        if with_effort { if let Some(effort) = parsed.get("reasoning-effort") { b["reasoning_effort"] = json!(effort); } }
        b
    };
    let timeout = mem_brand::env_var("FACT_EXTRACT_TIMEOUT_SECS").ok().and_then(|v|v.parse().ok()).unwrap_or(DEFAULT_FACT_EXTRACT_TIMEOUT_SECS);
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout);
    let mut with_format = true;
    let mut with_effort = parsed.get("reasoning-effort").is_some();
    let mut calls = 0u64;
    let mut prompt_tokens = 0u64;
    let mut completion_tokens = 0u64;
    let mut last = String::new();
    // Repetition-loop escape hatch, content faults ONLY: a deterministic
    // temperature-0 generation that truncates or degenerates into malformed
    // JSON replays the exact same failure on every retry, so the first
    // content-fault retry bumps temperature to 0.2 and subsequent ones to
    // 0.4. Transport and HTTP 429/5xx retries stay strictly deterministic.
    let mut content_fault_retries = 0u32;
    for attempt in 0..4 {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            last = format!("extraction timed out after overall {timeout}s deadline: {last}");
            break;
        }
        let mut req = ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(30))
                .timeout_read(remaining)
                .build()
            .post(url).set("Content-Type","application/json").set("User-Agent", mem_brand::CAPTURE_USER_AGENT);
        if let (Some(header), Some(session_id)) = (parsed.get("session-header"), parsed.get("session-id")) {
            req = req.set(header, session_id);
        }
        if let Some(k) = &key { req = req.set("Authorization",&format!("Bearer {k}")); }
        let temperature = match content_fault_retries {
            0 => 0.0,
            1 => 0.2,
            _ => 0.4,
        };
        calls += 1;
        match req.send_json(make_body(with_format, with_effort, temperature)) {
            Ok(resp) => {
                let body = match resp.into_string() {
                    Ok(body) => body,
                    Err(e) => {
                        last = format!("reading openai response failed: {e}");
                        let delay = Duration::from_millis(retry_delay_ms(None, attempt));
                        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() { break; }
                        std::thread::sleep(delay.min(remaining));
                        continue;
                    }
                };
                let v: Value = match serde_json::from_str(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        let tail: String = body.chars().rev().take(120).collect::<String>().chars().rev().collect();
                        last = format!("parse openai response failed: {e}; body_len={} tail={tail:?}", body.len());
                        let delay = Duration::from_millis(retry_delay_ms(None, attempt));
                        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                        if remaining.is_zero() { break; }
                        std::thread::sleep(delay.min(remaining));
                        continue;
                    }
                };
                prompt_tokens += v.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                completion_tokens += v.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0);
                let finish_reason = v["choices"][0]["finish_reason"].as_str().unwrap_or("");
                if finish_reason == "length" {
                    // Truncated generation: the JSON payload is incomplete by
                    // construction. A temperature-0 replay reproduces the
                    // identical truncation, so this is a content fault.
                    last = "openai response truncated (finish_reason=length)".to_string();
                    content_fault_retries += 1;
                    // No backoff: the server answered successfully, so there is
                    // no congestion signal — the retry is a fresh generation.
                    if deadline.saturating_duration_since(std::time::Instant::now()).is_zero() { break; }
                    continue;
                }
                if let Some(c) = v["choices"][0]["message"]["content"].as_str().filter(|c| !c.is_empty()) {
                    // Structural validation before accepting: the payload must
                    // parse as JSON and carry the `facts` array parse_and_ground
                    // expects. A degenerate or repetition-loop reply is a
                    // retryable content fault, never a silent empty extraction.
                    let stripped = strip_fence(c);
                    let shape_ok = serde_json::from_str::<Value>(&stripped)
                        .map(|val| val.get("facts").and_then(Value::as_array).is_some())
                        .unwrap_or(false);
                    if shape_ok {
                        return Ok((c.to_string(),calls,prompt_tokens,completion_tokens));
                    }
                    let tail: String = stripped.chars().rev().take(80).collect::<String>().chars().rev().collect();
                    last = format!("malformed extraction JSON: payload does not parse to an object with a facts array; len={} tail={tail:?}", stripped.len());
                    content_fault_retries += 1;
                    if deadline.saturating_duration_since(std::time::Instant::now()).is_zero() { break; }
                    continue;
                }
                let finish_reason = if finish_reason.is_empty() { "missing" } else { finish_reason };
                last = format!("response missing choices[0].message.content; finish_reason={finish_reason}");
            }
            Err(ureq::Error::Status(400, resp)) if with_format || with_effort => {
                let v = resp.into_json::<Value>().unwrap_or_else(|_| json!({}));
                if with_effort {
                    with_effort = false;
                    last = "endpoint rejected reasoning_effort; retrying without it".into();
                    continue;
                }
                if with_format {
                    with_format = false;
                    last = "endpoint rejected response_format; retrying without it".into();
                    continue;
                }
                return Err(ProcessorError { message: format!("openai-compat HTTP 400 after optional-parameter fallback: {}", v["error"].as_str().unwrap_or("bad request")), calls, prompt_tokens, completion_tokens });
            }
            Err(ureq::Error::Status(code, resp)) if matches!(code,429|500|502|503|504) => {
                let delay = retry_delay_ms(Some(&resp), attempt);
                last = format!("openai-compat HTTP {code}");
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() { break; }
                std::thread::sleep(Duration::from_millis(delay).min(remaining));
                continue;
            }
            Err(e) => {
                last = format!("openai-compat call: {e}");
                if matches!(e, ureq::Error::Transport(_)) {
                    let delay = Duration::from_millis(retry_delay_ms(None, attempt));
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() { break; }
                    std::thread::sleep(delay.min(remaining));
                    continue;
                }
                return Err(ProcessorError { message: last, calls, prompt_tokens, completion_tokens });
            }
        }
    }
    Err(ProcessorError { message: last, calls, prompt_tokens, completion_tokens })
}

fn invoke_processor(parsed: &crate::args::Args, session: &SessionInput) -> ProcessorResult {
    if let Some(cmd) = parsed.get("processor-cmd") {
        command_processor(cmd, session)
    } else {
        openai_processor(parsed, parsed.get("openai-compat-url").unwrap(), session)
    }
}

fn normalized_entity_key(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

fn ground_fact(project: &str, session: &SessionInput, raw: &Value, extractor_default: &str) -> Result<ExtractedFact, String> {
    let get = |k: &str| raw[k].as_str().unwrap_or("").trim().to_string();
    let subject = get("subject");
    let mut predicate = get("predicate")
        .chars()
        .map(|c| if c == ' ' || c == '-' { '_' } else { c.to_ascii_lowercase() })
        .collect::<String>();
    let raw_has_assistant_ref = raw.get("tags")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().filter_map(Value::as_str).map(normalize_extracted_tag).any(|t| t == "assistant_ref"));
    if raw_has_assistant_ref && subject.eq_ignore_ascii_case("user") && predicate == "recommended" {
        predicate = "was_recommended".to_string();
    }
    let object_text = get("object_text");
    let passage_id = get("passage_id");
    let quote = get("quote");
    if subject.is_empty() { return Err("subject must be non-empty".into()); }
    if !valid_predicate(&predicate) { return Err("predicate must be snake_case verb phrase".into()); }
    if object_text.is_empty() { return Err("object_text must be non-empty".into()); }
    let entity_kind = match raw.get("entity_kind") {
        None => "other".to_string(),
        Some(Value::String(_)) => {
            let k = get("entity_kind").to_ascii_lowercase();
            if valid_entity_kind(&k) { k } else { return Err("entity_kind is invalid".into()); }
        }
        _ => return Err("entity_kind must be a string when present".into()),
    };
    let requested_cardinality = get("slot_cardinality");
    if !matches!(requested_cardinality.as_str(), "single"|"multi") { return Err("slot_cardinality must be single or multi".into()); }
    let cardinality = ontology_slot_cardinality(&predicate).to_string();
    let mut valid_from = get("valid_from");
    if valid_from.is_empty() { valid_from = session.occurred_at.clone(); }
    if !valid_date(&valid_from) { return Err(format!("valid_from must be a valid calendar date, got {valid_from:?}")); }
    let Some((_, passage_text)) = session.passages.iter().find(|(pid,_)| pid == &passage_id) else {
        return Err(format!("passage_id {passage_id:?} is not present in session"));
    };
    if quote.is_empty() { return Err("quote must be non-empty".into()); }
    let Some(span_start) = passage_text.find(&quote) else {
        return Err("quote is not an exact verbatim substring of the referenced passage".into());
    };
    let span_end = span_start + quote.len();
    let span_digest = sha256_hex(quote.as_bytes())[..24].to_string();
    let aliases: Vec<String> = match raw.get("subject_aliases") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) if arr.iter().all(Value::is_string) => arr.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => return Err("subject_aliases must be an array of strings".into()),
    };
    if let Some(oe) = raw.get("object_entity") {
        if !oe.is_null() && !oe.is_string() {
            return Err("object_entity must be a string or null".into());
        }
    }
    let mut tags: Vec<String> = match raw.get("tags") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) if arr.iter().all(Value::is_string) => {
            arr.iter()
                .filter_map(Value::as_str)
                .map(normalize_extracted_tag)
                .filter(|t| VALID_FACT_TAGS.contains(&t.as_str()))
                .collect()
        }
        _ => return Err("tags must be an array of strings".into()),
    };
    tags.sort();
    tags.dedup();
    tags.truncate(8);
    let mut supports = vec![json!({"passage_id": passage_id, "span_start": span_start, "span_end": span_end, "span_digest": span_digest})];
    match raw.get("extra_quotes") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            if arr.len() > 2 { return Err("extra_quotes may add at most two additional supports".into()); }
            for extra in arr {
                let epid = extra["passage_id"].as_str().unwrap_or("").trim();
                let equote = extra["quote"].as_str().unwrap_or("").trim();
                if epid.is_empty() || equote.is_empty() { return Err("extra_quotes require passage_id and quote".into()); }
                let Some((_, ptext)) = session.passages.iter().find(|(pid,_)| pid == epid) else {
                    return Err(format!("extra quote passage_id {epid:?} is not present in session"));
                };
                let Some(estart) = ptext.find(equote) else {
                    return Err("extra quote is not an exact verbatim substring of the referenced passage".into());
                };
                let eend = estart + equote.len();
                supports.push(json!({"passage_id": epid, "span_start": estart, "span_end": eend, "span_digest": sha256_hex(equote.as_bytes())[..24]}));
            }
        }
        _ => return Err("extra_quotes must be an array".into()),
    }
    if supports.len() > 3 { return Err("a fact may carry at most three supports".into()); }
    let mut idem_src = format!("{project}|{}|{subject}|{predicate}|{object_text}|{passage_id}|{span_start}|{span_end}", session.session_id);
    // v1 cache writes knew nothing about tags, extra supports, or entity
    // metadata. Keep the legacy base key unchanged for that exact default
    // shape, but cover every other payload-bearing extraction field in the
    // enrichment digest. Otherwise two model outputs can share the base key
    // while differing only in object_entity, aliases, kind, or valid_from; those
    // collisions otherwise trip the server's same-key/different-payload conflict.
    let canonical_tags: Vec<String> = tags.clone();
    let mut canonical_supports: Vec<(String, u64, u64, String)> = supports.iter().map(|s| {
        (
            s["passage_id"].as_str().unwrap_or_default().to_string(),
            s["span_start"].as_u64().unwrap_or_default(),
            s["span_end"].as_u64().unwrap_or_default(),
            s["span_digest"].as_str().unwrap_or_default().to_string(),
        )
    }).collect();
    canonical_supports.sort();
    canonical_supports.dedup();
    let mut canonical_aliases: Vec<String> = aliases.iter().map(|a| normalized_entity_key(a)).filter(|a| !a.is_empty()).collect();
    canonical_aliases.sort();
    canonical_aliases.dedup();
    let canonical_object_entity = raw.get("object_entity")
        .and_then(Value::as_str)
        .map(normalized_entity_key)
        .filter(|v| !v.is_empty());
    let extractor = mem_brand::env_var("FACT_EXTRACTOR_ID").unwrap_or_else(|_| extractor_default.to_string());
    let fact_semantics = fact_semantics_for(&predicate, &cardinality);
    let metadata_enriched = entity_kind != "other"
        || !canonical_aliases.is_empty()
        || canonical_object_entity.is_some()
        || valid_from != session.occurred_at;
    // fact_semantics "membership" is the cardinality default for multi rows,
    // so it changes nothing in the server's payload hash; state/episode carry
    // information and must be key-covered. extractor_id enters the key whenever
    // it differs from the core legacy default ("manual"): extraction always
    // uses a real extractor identity, so in practice every extracted key is
    // extractor-scoped and changing only the extractor can never collide with
    // a same-key/different-payload rejection.
    let semantics_enriched = fact_semantics != default_semantics_for_cardinality(&cardinality);
    if !canonical_tags.is_empty() || canonical_supports.len() > 1 || metadata_enriched || semantics_enriched || extractor != "manual" {
        let canonical = json!({
            "tags": canonical_tags,
            "supports": canonical_supports,
            "entity_kind": entity_kind,
            "subject_aliases": canonical_aliases,
            "object_entity": canonical_object_entity,
            "slot_cardinality": cardinality,
            "valid_from": valid_from,
            "extractor_id": extractor,
            "fact_semantics": fact_semantics,
        }).to_string();
        idem_src.push_str(&format!("|enrichment:{}", sha256_hex(canonical.as_bytes())));
    }
    let idempotency_key = format!("fx-{}", &sha256_hex(idem_src.as_bytes())[..32]);
    let fact = json!({
        "idempotency_key": idempotency_key,
        "project": project,
        "subject": subject,
        "subject_aliases": aliases,
        "entity_kind": entity_kind,
        "predicate": predicate,
        "object_text": object_text,
        "object_entity": raw.get("object_entity").cloned().unwrap_or(Value::Null),
        "slot_cardinality": cardinality,
        "valid_from": valid_from,
        "extractor_id": extractor,
        "fact_semantics": fact_semantics,
        "tags": tags,
        "supports": supports,
    });
    let _ = (span_start, span_end, span_digest);
    Ok(ExtractedFact { fact })
}

fn extractor_id(parsed: &crate::args::Args) -> String {
    let identity = if let Some(cmd) = parsed.get("processor-cmd") {
        format!("command:{cmd}")
    } else {
        format!(
            "openai:{}:{}",
            parsed.get("openai-compat-url").unwrap_or(""),
            parsed.get("model").unwrap_or("")
        )
    };
    // FROZEN v1 idempotency prefix — must remain byte-identical forever so
    // pre-rename spool entries stay deduplicated against server state.
    format!("ganesh-capture-facts-{}", &sha256_hex(identity.as_bytes())[..16])
}

fn parse_and_ground(project: &str, session: &SessionInput, raw: &str, totals: &mut Totals, extractor_default: &str) -> Result<Vec<Value>, String> {
    let clean = strip_fence(raw);
    let doc: Value = serde_json::from_str(&clean).map_err(|e| format!("malformed extraction JSON: {e}"))?;
    let arr = doc["facts"].as_array().ok_or("extraction JSON requires a facts array")?;
    totals.proposed += arr.len() as u64;
    let mut valid = Vec::new();
    for raw_fact in arr {
        match ground_fact(project, session, raw_fact, extractor_default) {
            Ok(g) => {
                totals.locally_valid += 1;
                valid.push(g.fact);
            }
            Err(_) => totals.locally_rejected += 1,
        }
    }
    Ok(valid)
}

fn post_fact(rest: &str, key: &str, fact: &Value) -> Result<String, String> {
    let url = format!("{}/v1/facts", rest.trim_end_matches('/'));
    match ureq::post(&url).set("Content-Type","application/json").set(mem_brand::AUTH_HEADER,key).send_json(fact.clone()) {
        Ok(resp) => {
            let v: Value = resp.into_json().map_err(|e| format!("parse fact receipt: {e}"))?;
            Ok(v["status"].as_str().unwrap_or("").to_string())
        }
        Err(ureq::Error::Status(code, resp)) => {
            let v = resp.into_json::<Value>().unwrap_or_else(|_| json!({}));
            Err(format!("HTTP {code}: {}", v["error"].as_str().unwrap_or("fact write rejected")))
        }
        Err(e) => Err(format!("fact write transport: {e}")),
    }
}

fn run_indexed_jobs<T, F, P>(len: usize, concurrency: usize, delay_ms: u64, job: F, on_panic: P) -> Vec<(usize, T)>
where
    T: Send,
    F: Fn(usize) -> T + Sync,
    P: Fn() -> T + Sync,
{
    let mut out = Vec::new();
    if concurrency == 1 || len == 0 {
        for idx in 0..len {
            if idx > 0 && delay_ms > 0 { std::thread::sleep(Duration::from_millis(delay_ms)); }
            out.push((idx, job(idx)));
        }
        return out;
    }
    let workers = concurrency.min(len);
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..workers {
            let next = &next;
            let job = &job;
            handles.push(scope.spawn(move || {
                let mut local = Vec::new();
                loop {
                    let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if idx >= len { break; }
                    if !local.is_empty() && delay_ms > 0 { std::thread::sleep(Duration::from_millis(delay_ms)); }
                    local.push((idx, job(idx)));
                }
                local
            }));
        }
        for handle in handles {
            match handle.join() {
                Ok(local) => out.extend(local),
                Err(_) => out.push((usize::MAX, on_panic())),
            }
        }
    });
    out.sort_by_key(|(idx, _)| *idx);
    out
}

pub(crate) fn run_facts_profile(parsed: &crate::args::Args, project: &str) -> i32 {
    if let Err(e) = crate::args::validate_session_flags(parsed) {
        eprintln!("error: {e}");
        return 2;
    }
    let apply = parsed.has("apply");
    let mode = parsed.get("mode").unwrap_or("spool");
    if apply && mode != "direct" {
        eprintln!("error: --profile facts supports writes only through --apply --mode direct");
        return 2;
    }
    if let Some(v) = parsed.get("rpm-delay-ms") {
        if v.parse::<u64>().is_err() {
            eprintln!("error: --rpm-delay-ms must be a numeric millisecond value");
            return 2;
        }
    }
    if let Some(v) = parsed.get("reasoning-effort") {
        if !matches!(v, "low"|"medium"|"high"|"none") {
            eprintln!("error: --reasoning-effort must be low, medium, high, or none");
            return 2;
        }
    }
    if let Some(v) = parsed.get("concurrency") {
        match v.parse::<usize>() { Ok(n) if (1..=8).contains(&n) => {}, _ => {
            eprintln!("error: --concurrency must be an integer from 1 through 8");
            return 2;
        }}
    }
    let since = match parsed.get("since") {
        Some(s) if crate::proposal::parse_date_unix(s).is_some() => Some(s.to_string()),
        Some(s) => {
            eprintln!("error: --since must be a valid calendar date YYYY-MM-DD, got {s:?}");
            return 2;
        }
        None => None,
    };
    let nonempty_env = |name: &str| std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false);
    if apply && mode == "direct" && !nonempty_env("MEM_REST_URL") {
        eprintln!("error: MEM_REST_URL is required in direct mode");
        return 2;
    }
    if apply && mode == "direct" && !nonempty_env("MEM_API_KEY") {
        eprintln!("error: MEM_API_KEY is required in direct mode — writes authenticate by key and an empty key owns no projects");
        return 2;
    }
    let mut sessions = match load_sessions(parsed) {
        Ok(v)=>v,
        Err(e)=>{eprintln!("error: {e}");return 2}
    };
    let mut sessions_excluded_by_since = 0u64;
    if let Some(cutoff) = &since {
        let before = sessions.len() as u64;
        sessions.retain(|session| session.occurred_at.as_str() >= cutoff.as_str());
        sessions_excluded_by_since = before - sessions.len() as u64;
    }
    let mut totals = Totals::default();
    let mut session_errors = Vec::new();
    let delay_ms: u64 = parsed.get("rpm-delay-ms").and_then(|v|v.parse().ok()).unwrap_or(0);
    let concurrency: usize = parsed.get("concurrency").and_then(|v| v.parse().ok()).unwrap_or(1).clamp(1, 8);
    totals.sessions_attempted = sessions.len() as u64;
    let raw_results: Vec<(usize, ProcessorResult)> = run_indexed_jobs(
        sessions.len(),
        concurrency,
        delay_ms,
        |idx| invoke_processor(parsed, &sessions[idx]),
        || Err(ProcessorError::zero("extraction worker panicked".into())),
    );
    let mut all_facts = Vec::new();
    for (idx, result) in raw_results {
        if idx == usize::MAX { totals.sessions_failed += 1; session_errors.push(json!({"session_id":"unknown","error":"extraction worker panicked"})); continue; }
        let session = &sessions[idx];
        // Usage accounting is unconditional: provider calls and tokens count
        // toward totals whether the extraction succeeded, failed grounding,
        // or exhausted every retry — a failed batch still cost real money.
        match result {
            Ok((raw, calls, pt, ct)) => {
                totals.provider_calls += calls;
                totals.prompt_tokens += pt;
                totals.completion_tokens += ct;
                let extractor = extractor_id(parsed);
                match parse_and_ground(project, session, &raw, &mut totals, &extractor) {
                    Ok(facts) => all_facts.extend(facts),
                    Err(e) => {
                        totals.sessions_failed += 1;
                        session_errors.push(json!({"session_id": session.session_id.as_str(), "error": e}));
                    }
                }
            }
            Err(perr) => {
                totals.provider_calls += perr.calls;
                totals.prompt_tokens += perr.prompt_tokens;
                totals.completion_tokens += perr.completion_tokens;
                totals.sessions_failed += 1;
                session_errors.push(json!({"session_id": session.session_id.as_str(), "error": perr.message}));
            }
        }
    }
    let mut write_errors = Vec::new();
    if apply {
        let rest = mem_brand::env_var("REST_URL").unwrap_or_default();
        let key = mem_brand::env_var("API_KEY").unwrap_or_default();
        for fact in &all_facts {
            match post_fact(&rest, &key, fact) {
                Ok(status) if status == "inserted" => totals.inserted += 1,
                Ok(status) if status == "merged" => totals.merged += 1,
                Ok(status) if status == "already_present" => totals.already_present += 1,
                Ok(status) => { totals.server_rejected += 1; write_errors.push(json!({"status":status})); }
                Err(e) => { totals.server_rejected += 1; write_errors.push(json!({"error":e})); }
            }
        }
    }
    let summary = json!({
        "dry_run": !apply,
        "profile": "facts",
        "project": project,
        "sessions_attempted": totals.sessions_attempted,
        "sessions_excluded_by_since": sessions_excluded_by_since,
        "sessions_failed": totals.sessions_failed,
        "session_errors": session_errors,
        "proposed": totals.proposed,
        "locally_valid": totals.locally_valid,
        "locally_rejected": totals.locally_rejected,
        "inserted": totals.inserted,
        "merged": totals.merged,
        "already_present": totals.already_present,
        "server_rejected": totals.server_rejected,
        "server_rejections": write_errors,
        "provider_calls": totals.provider_calls,
        "token_usage": {"prompt_tokens": totals.prompt_tokens, "completion_tokens": totals.completion_tokens},
        "facts": if apply { Value::Null } else { json!(all_facts) },
    });
    println!("{}", serde_json::to_string_pretty(&summary).unwrap());
    if totals.sessions_failed > 0 || totals.server_rejected > 0 { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> SessionInput {
        parse_session(r#"{"session_id":"s1","occurred_at":"2026-01-02","passages":[{"passage_id":"p1","text":"Alice lives in Paris. She likes tea."}]}"#, "fixture").unwrap()
    }

    #[test]
    fn verbatim_fact_is_grounded_to_exact_bytes() {
        let s = fixture();
        let mut t = Totals::default();
        let facts = parse_and_ground("alpha", &s, r#"{"facts":[{"subject":"Alice","subject_aliases":[],"entity_kind":"person","predicate":"lives_in","object_text":"Paris","slot_cardinality":"single","valid_from":"2026-01-02","passage_id":"p1","quote":"Alice lives in Paris"}]}"#, &mut t, "test-extractor").unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0]["supports"][0]["span_start"].as_u64().unwrap(), 0);
        assert_eq!(facts[0]["supports"][0]["span_end"].as_u64().unwrap(), 20);
        assert_eq!(t.locally_valid, 1);
    }

    #[test]
    fn llm_schema_variants_are_normalized_without_weakening_grounding() {
        let s = fixture();
        let mut t = Totals::default();
        let facts = parse_and_ground("alpha", &s, r#"{"facts":[
            {"subject":"Alice","predicate":"Lives In","object_text":"Paris","slot_cardinality":"single","valid_from":"2026-01-02","passage_id":"p1","quote":"Alice lives in Paris"},
            {"subject":"Alice","subject_aliases":null,"entity_kind":"PERSON","predicate":"likes-tea","object_text":"tea","slot_cardinality":"multi","valid_from":"2026-01-02","passage_id":"p1","quote":"likes tea"}
        ]}"#, &mut t, "test-extractor").unwrap();
        assert_eq!(facts.len(), 2, "missing/null aliases, omitted kind, and mutable predicate case/separators normalize");
        assert_eq!(facts[0]["subject_aliases"], json!([]));
        assert_eq!(facts[0]["entity_kind"], "other");
        assert_eq!(facts[0]["predicate"], "lives_in");
        assert_eq!(facts[1]["entity_kind"], "person");
        assert_eq!(facts[1]["predicate"], "likes_tea");
        assert_eq!(t.locally_valid, 2);
    }

    #[test]
    fn assistant_user_recommendation_is_normalized_to_passive_attribution() {
        let s = fixture();
        let mut t = Totals::default();
        let facts = parse_and_ground("alpha", &s, r#"{"facts":[{"subject":"User","predicate":"recommended","object_text":"mint tea","slot_cardinality":"multi","valid_from":"2026-01-02","tags":["assistant_ref"],"passage_id":"p1","quote":"likes tea"}]}"#, &mut t, "test-extractor").unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0]["predicate"], "was_recommended");
        assert_eq!(facts[0]["slot_cardinality"], "multi");
    }

    #[test]
    fn malformed_alias_kind_and_predicate_shapes_remain_fail_closed() {
        let s = fixture();
        let mut t = Totals::default();
        let facts = parse_and_ground("alpha", &s, r#"{"facts":[
            {"subject":"Alice","subject_aliases":{"name":"Al"},"entity_kind":"person","predicate":"lives_in","object_text":"Paris","slot_cardinality":"single","valid_from":"2026-01-02","passage_id":"p1","quote":"Alice lives in Paris"},
            {"subject":"Alice","subject_aliases":[],"entity_kind":"human","predicate":"lives_in","object_text":"Paris","slot_cardinality":"single","valid_from":"2026-01-02","passage_id":"p1","quote":"Alice lives in Paris"},
            {"subject":"Alice","subject_aliases":[],"entity_kind":null,"predicate":"lives_in","object_text":"Paris","slot_cardinality":"single","valid_from":"2026-01-02","passage_id":"p1","quote":"Alice lives in Paris"},
            {"subject":"Alice","subject_aliases":["Al",7],"entity_kind":"person","predicate":"lives_in","object_text":"Paris","slot_cardinality":"single","valid_from":"2026-01-02","passage_id":"p1","quote":"Alice lives in Paris"},
            {"subject":"Alice","subject_aliases":[],"entity_kind":"person","predicate":"lives/in","object_text":"Paris","slot_cardinality":"single","valid_from":"2026-01-02","passage_id":"p1","quote":"Alice lives in Paris"}
        ]}"#, &mut t, "test-extractor").unwrap();
        assert!(facts.is_empty());
        assert_eq!(t.locally_rejected, 5);
    }

    #[test]
    fn non_verbatim_and_malformed_facts_are_locally_rejected() {
        let s = fixture();
        let mut t = Totals::default();
        let facts = parse_and_ground("alpha", &s, r#"{"facts":[{"subject":"Alice","predicate":"lives_in","object_text":"Paris","slot_cardinality":"single","valid_from":"2026-01-02","passage_id":"p1","quote":"Alice resides in Paris"},{"subject":"Bob","predicate":"likes","object_text":"tea","slot_cardinality":"bogus","valid_from":"2026-01-02","passage_id":"p1","quote":"likes tea"}]}"#, &mut t, "test-extractor").unwrap();
        assert!(facts.is_empty());
        assert_eq!(t.locally_rejected, 2);
    }

    #[test]
    fn malformed_json_is_a_session_error_not_zero_valid_output() {
        let s = fixture();
        let mut t = Totals::default();
        assert!(parse_and_ground("alpha", &s, "not json", &mut t, "test-extractor").is_err());
    }

    /// Spawn a mock HTTP server that binds its own ephemeral port and writes
    /// it to a port file. The classic alternative — bind a probe listener,
    /// drop it, then have the child rebind the number — opens a race window
    /// in which another parallel test can claim the same port, cross-wiring
    /// two mock servers; under full-workspace test load that race produced
    /// spurious extra retries and exact-call-count failures. Having the child
    /// bind port 0 itself and report back eliminates the window entirely.
    fn spawn_port_file_server(server: &str, extra_args: &[String], port_file: &std::path::Path) -> (u16, std::process::Child) {
        // Exec the python3 interpreter with the script as an argument rather
        // than exec'ing the script through its shebang: ETXTBSY ("Text file
        // busy") can only hit the exec target, and the interpreter binary is
        // never open for writing, whereas a just-written script file can be —
        // Linux CI observed exactly that flake. sys.argv positions are
        // identical either way, so the mock scripts need no changes.
        let mut cmd = std::process::Command::new("python3");
        cmd.arg(server);
        cmd.arg(port_file);
        for a in extra_args {
            cmd.arg(a);
        }
        let mut child = cmd.spawn().unwrap();
        for _ in 0..500 {
            if let Ok(s) = std::fs::read_to_string(port_file) {
                if let Ok(p) = s.trim().parse::<u16>() {
                    return (p, child);
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("mock server {server} did not report its port within 10s")
    }

    fn write_exe(dir: &std::path::Path, name: &str, body: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path.to_string_lossy().to_string()
    }

    #[test]
    fn extraction_work_queue_preserves_session_order_with_slow_job() {
        let out = run_indexed_jobs(
            7,
            3,
            0,
            |idx| {
                if idx == 0 { std::thread::sleep(Duration::from_millis(30)); }
                idx
            },
            || usize::MAX,
        );
        assert_eq!(out.iter().map(|(idx, value)| (*idx, *value)).collect::<Vec<_>>(), (0..7).map(|i| (i, i)).collect::<Vec<_>>());
    }

    #[test]
    fn openai_processor_retries_truncated_response_body() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("mem-fact-truncated-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = write_exe(&dir, "truncated_mock.py", r#"#!/usr/bin/env python3
import json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
class H(BaseHTTPRequestHandler):
    n = 0
    def do_POST(self):
        type(self).n += 1
        self.rfile.read(int(self.headers.get('content-length', '0')))
        if type(self).n == 1:
            data = b'{"choices":[{"message":{"content":"truncated'
        else:
            content = json.dumps({'facts': []})
            data = json.dumps({'choices': [{'message': {'content': content}, 'finish_reason': 'stop'}], 'usage': {'prompt_tokens': 3, 'completion_tokens': 2}}).encode()
        self.send_response(200)
        self.send_header('content-type', 'application/json')
        self.send_header('content-length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def log_message(self, *args):
        pass
srv = ThreadingHTTPServer(('127.0.0.1', 0), H)
with open(sys.argv[1], 'w') as pf:
    pf.write(str(srv.server_address[1]))
srv.serve_forever()
"#);
        let port_file = dir.join("port");
        let (port, mut child) = spawn_port_file_server(&server, &[], &port_file);
        let args = crate::args::parse(&["--model".into(), "mock-model".into()], &[]).unwrap();
        let session = SessionInput { session_id: "s".into(), occurred_at: "2026-01-02".into(), passages: vec![("p".into(), "Alice lives in Paris.".into())] };
        let (raw, calls, pt, ct) = openai_processor(&args, &format!("http://127.0.0.1:{port}/v1/chat/completions"), &session).unwrap();
        assert_eq!(raw, r#"{"facts": []}"#);
        assert!(calls >= 2, "truncated body must be retried, got {calls}");
        assert_eq!((pt, ct), (3, 2));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn openai_processor_retries_response_format_and_retry_after() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("mem-fact-openai-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = write_exe(&dir, "openai_mock.py", r#"#!/usr/bin/env python3
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
class H(BaseHTTPRequestHandler):
    n = 0
    def do_POST(self):
        type(self).n += 1
        n = type(self).n
        body = self.rfile.read(int(self.headers.get('content-length', '0')))
        req = json.loads(body)
        if n == 1:
            assert 'response_format' in req
            data = json.dumps({'error': {'message': 'unsupported parameter response_format'}}).encode()
            self.send_response(400)
        elif n == 2:
            assert 'response_format' not in req
            data = b'{"error":{"message":"rate limited"}}'
            self.send_response(429)
        else:
            content = json.dumps({'facts': []})
            data = json.dumps({'choices': [{'message': {'content': content}}], 'usage': {'prompt_tokens': 2, 'completion_tokens': 1}}).encode()
            self.send_response(200)
        if n == 2:
            self.send_header('Retry-After', '0')
        self.send_header('content-type', 'application/json')
        self.send_header('content-length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def log_message(self, *args):
        pass
srv = HTTPServer(('127.0.0.1', 0), H)
with open(sys.argv[1], 'w') as pf:
    pf.write(str(srv.server_address[1]))
srv.serve_forever()
"#);
        let port_file = dir.join("port");
        let (port, mut child) = spawn_port_file_server(&server, &[], &port_file);
        let args = crate::args::parse(&["--model".into(), "mock-model".into()], &[]).unwrap();
        let session = SessionInput { session_id: "s".into(), occurred_at: "2026-01-02".into(), passages: vec![("p".into(), "Alice lives in Paris.".into())] };
        let (raw, calls, pt, ct) = openai_processor(&args, &format!("http://127.0.0.1:{port}/v1/chat/completions"), &session).unwrap();
        assert_eq!(raw, r#"{"facts": []}"#);
        assert_eq!(calls, 3);
        assert_eq!((pt, ct), (2, 1));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn extractor_id_alone_changes_idempotency_key() {
        // Review 5.2: legacy default-shaped payloads once omitted extractor_id
        // from the capture key even though core includes it in the payload
        // hash, so changing only the extractor triggered a same-key/
        // different-payload rejection. The key must be extractor-scoped.
        let s = fixture();
        let mut t = Totals::default();
        let raw = r#"{"facts":[{"subject":"Alice","predicate":"lives_in","object_text":"Paris","slot_cardinality":"single","valid_from":"2026-01-02","passage_id":"p1","quote":"Alice lives in Paris"}]}"#;
        std::env::remove_var("MEM_FACT_EXTRACTOR_ID");
        let key_a = parse_and_ground("alpha", &s, raw, &mut t, "extractor-one").unwrap()[0]["idempotency_key"].as_str().unwrap().to_string();
        let key_b = parse_and_ground("alpha", &s, raw, &mut t, "extractor-two").unwrap()[0]["idempotency_key"].as_str().unwrap().to_string();
        let key_a2 = parse_and_ground("alpha", &s, raw, &mut t, "extractor-one").unwrap()[0]["idempotency_key"].as_str().unwrap().to_string();
        assert_ne!(key_a, key_b, "changing only extractor_id must produce a distinct key");
        assert_eq!(key_a, key_a2, "same extractor replays deterministically");
    }

    #[test]
    fn v2_enrichment_changes_idempotency_key_without_changing_legacy_v1_key() {
        let s = parse_session(r#"{"session_id":"s1","occurred_at":"2026-01-02","passages":[{"passage_id":"p1","text":"I ran five miles and ate oatmeal."},{"passage_id":"p2","text":"The run was five miles."}]}"#, "fixture").unwrap();
        let mut t = Totals::default();
        let base = r#"{"facts":[{"subject":"User","predicate":"did_activity","object_text":"ran five miles and ate oatmeal","slot_cardinality":"multi","valid_from":"2026-01-02","passage_id":"p1","quote":"I ran five miles and ate oatmeal"}]}"#;
        let v1a = parse_and_ground("alpha", &s, base, &mut t, "test-extractor").unwrap()[0]["idempotency_key"].as_str().unwrap().to_string();
        let v1b = parse_and_ground("alpha", &s, base, &mut t, "test-extractor").unwrap()[0]["idempotency_key"].as_str().unwrap().to_string();
        assert_eq!(v1a, v1b, "legacy tagless single-support writes must keep exact idempotent keys");
        let enriched_raw = r#"{"facts":[{"subject":"User","predicate":"did_activity","object_text":"ran five miles and ate oatmeal","slot_cardinality":"multi","valid_from":"2026-01-02","tags":["Exercise"],"passage_id":"p1","quote":"I ran five miles and ate oatmeal","extra_quotes":[{"passage_id":"p2","quote":"The run was five miles"}]}]}"#;
        let v2a = parse_and_ground("alpha", &s, enriched_raw, &mut t, "test-extractor").unwrap()[0]["idempotency_key"].as_str().unwrap().to_string();
        let v2b = parse_and_ground("alpha", &s, enriched_raw, &mut t, "test-extractor").unwrap()[0]["idempotency_key"].as_str().unwrap().to_string();
        assert_eq!(v2a, v2b, "exact v2 replay remains idempotent");
        assert_ne!(v1a, v2a, "tags/extra-support enrichment must produce a distinct merge-eligible write key");
    }


    #[test]
    fn tag_vocabulary_and_cardinality_ontology_are_enforced_deterministically() {
        let s = fixture();
        let mut t = Totals::default();
        let facts = parse_and_ground("alpha", &s, r#"{"facts":[
          {"subject":"Alice","predicate":"likes","object_text":"tea","slot_cardinality":"single","valid_from":"2026-01-02","tags":["Exercise","photography","food","created","health"],"passage_id":"p1","quote":"likes tea"},
          {"subject":"Alice","predicate":"current_location","object_text":"Paris","slot_cardinality":"multi","valid_from":"2026-01-02","passage_id":"p1","quote":"Alice lives in Paris"},
          {"subject":"Alice","predicate":"favorite_color","object_text":"blue","slot_cardinality":"multi","valid_from":"2026-01-02","passage_id":"p1","quote":"Alice lives in Paris"}
        ]}"#, &mut t, "test-extractor").unwrap();
        assert_eq!(facts.len(), 3);
        assert_eq!(facts[0]["tags"], json!(["exercise", "food", "health"]), "out-of-vocabulary tags are dropped in canonical sorted order");
        assert_eq!(facts[0]["slot_cardinality"], "multi", "repeatable predicates must be multi even when the model says single");
        assert_eq!(facts[1]["slot_cardinality"], "single");
        assert_eq!(facts[2]["slot_cardinality"], "single");
    }


    #[test]
    fn payload_bearing_metadata_changes_idempotency_key_deterministically() {
        let s = parse_session(r#"{"session_id":"s1","occurred_at":"2026-01-02","passages":[{"passage_id":"p1","text":"I visited Saks."}]}"#, "fixture").unwrap();
        let mut t = Totals::default();
        let base = r#"{"facts":[{"subject":"User","predicate":"visited","object_text":"Saks","slot_cardinality":"multi","valid_from":"2026-01-02","passage_id":"p1","quote":"I visited Saks"}]}"#;
        let base_key = parse_and_ground("alpha", &s, base, &mut t, "test-extractor").unwrap()[0]["idempotency_key"].as_str().unwrap().to_string();
        for raw in [
            r#"{"facts":[{"subject":"User","predicate":"visited","object_text":"Saks","object_entity":"Saks","slot_cardinality":"multi","valid_from":"2026-01-02","passage_id":"p1","quote":"I visited Saks"}]}"#,
            r#"{"facts":[{"subject":"User","entity_kind":"person","predicate":"visited","object_text":"Saks","slot_cardinality":"multi","valid_from":"2026-01-02","passage_id":"p1","quote":"I visited Saks"}]}"#,
            r#"{"facts":[{"subject":"User","predicate":"visited","object_text":"Saks","slot_cardinality":"multi","valid_from":"2026-01-01","passage_id":"p1","quote":"I visited Saks"}]}"#,
        ] {
            let key = parse_and_ground("alpha", &s, raw, &mut t, "test-extractor").unwrap()[0]["idempotency_key"].as_str().unwrap().to_string();
            assert_ne!(key, base_key, "metadata that changes write payload must not collide with the base extraction key");
            let replay = parse_and_ground("alpha", &s, raw, &mut t, "test-extractor").unwrap()[0]["idempotency_key"].as_str().unwrap().to_string();
            assert_eq!(key, replay, "canonical metadata key must be deterministic");
        }
    }

    #[test]
    fn tags_and_extra_quotes_are_grounded_into_multiple_supports() {
        let s = parse_session(r#"{"session_id":"s1","occurred_at":"2026-01-02","passages":[{"passage_id":"p1","text":"I ran five miles and ate oatmeal."},{"passage_id":"p2","text":"The run was five miles."}]}"#, "fixture").unwrap();
        let mut t = Totals::default();
        let facts = parse_and_ground("alpha", &s, r#"{"facts":[{"subject":"User","predicate":"did_activity","object_text":"ran five miles and ate oatmeal","slot_cardinality":"multi","valid_from":"2026-01-02","tags":["Exercise","food"],"passage_id":"p1","quote":"I ran five miles and ate oatmeal","extra_quotes":[{"passage_id":"p2","quote":"The run was five miles"}]}]}"#, &mut t, "test-extractor").unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0]["tags"], json!(["exercise", "food"]));
        assert_eq!(facts[0]["supports"].as_array().unwrap().len(), 2);
        assert_eq!(facts[0]["supports"][1]["passage_id"], "p2");
    }

    #[test]
    fn malformed_tags_and_ungrounded_extra_quotes_fail_closed() {
        let s = parse_session(r#"{"session_id":"s1","occurred_at":"2026-01-02","passages":[{"passage_id":"p1","text":"I ran five miles."}]}"#, "fixture").unwrap();
        let mut t = Totals::default();
        let facts = parse_and_ground("alpha", &s, r#"{"facts":[
          {"subject":"User","predicate":"did_activity","object_text":"ran","slot_cardinality":"multi","valid_from":"2026-01-02","tags":"exercise","passage_id":"p1","quote":"I ran five miles"},
          {"subject":"User","predicate":"did_activity","object_text":"ran","slot_cardinality":"multi","valid_from":"2026-01-02","tags":["exercise"],"passage_id":"p1","quote":"I ran five miles","extra_quotes":[{"passage_id":"p1","quote":"paraphrased"}]}
        ]}"#, &mut t, "test-extractor").unwrap();
        assert!(facts.is_empty());
        assert_eq!(t.locally_rejected, 2);
    }

    #[test]
    fn markdown_fence_is_stripped() {
        assert_eq!(strip_fence("```json\n{\"facts\":[]}\n```"), "{\"facts\":[]}");
    }
    fn write_header_capture_exe(dir: &std::path::Path, name: &str) -> String {
        write_exe(dir, name, r#"#!/usr/bin/env python3
import json, sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
class H(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get('content-length', '0')))
        with open(sys.argv[2], 'w') as f:
            f.write('\n'.join(f'{k}: {v}' for k, v in self.headers.items()))
        content = json.dumps({'facts': []})
        data = json.dumps({'choices': [{'message': {'content': content}}], 'usage': {'prompt_tokens': 1, 'completion_tokens': 1}}).encode()
        self.send_response(200)
        self.send_header('content-type', 'application/json')
        self.send_header('content-length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def log_message(self, *args):
        pass
srv = ThreadingHTTPServer(('127.0.0.1', 0), H)
with open(sys.argv[1], 'w') as pf:
    pf.write(str(srv.server_address[1]))
srv.serve_forever()
"#)
    }

    #[test]
    fn openai_processor_sends_user_agent_and_session_route() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("mem-fact-headers-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = write_header_capture_exe(&dir, "header_capture.py");
        let headers_path = dir.join("headers.txt");
        let port_file = dir.join("port");
        let (port, mut child) = spawn_port_file_server(&server, &[headers_path.to_string_lossy().to_string()], &port_file);
        let args = crate::args::parse(&[
            "--model".into(), "mock-model".into(),
            "--session-header".into(), "x-opencode-session".into(),
            "--session-id".into(), "mem-lme-question-1".into(),
        ], &[]).unwrap();
        let session = SessionInput { session_id: "s".into(), occurred_at: "2026-01-02".into(), passages: vec![("p".into(), "Alice lives in Paris.".into())] };
        let (raw, calls, pt, ct) = openai_processor(&args, &format!("http://127.0.0.1:{port}/v1/chat/completions"), &session).unwrap();
        assert_eq!(raw, r#"{"facts": []}"#);
        assert_eq!((calls, pt, ct), (1, 1, 1));
        let headers = std::fs::read_to_string(&headers_path).unwrap().to_ascii_lowercase();
        assert!(headers.contains("user-agent: mem-capture/0.1"), "{headers}");
        assert!(headers.contains("x-opencode-session: mem-lme-question-1"), "{headers}");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn session_header_flags_reject_auth_and_invalid_names() {
        let bad = crate::args::parse(&[
            "--session-header".into(), "authorization".into(),
            "--session-id".into(), "mem-test".into(),
        ], &[]).unwrap();
        assert!(crate::args::validate_session_flags(&bad).is_err());
        let bad = crate::args::parse(&[
            "--session-header".into(), "x-api-key".into(),
            "--session-id".into(), "mem-test".into(),
        ], &[]).unwrap();
        assert!(crate::args::validate_session_flags(&bad).is_err());
        let mismatch = crate::args::parse(&["--session-header".into(), "x-opencode-session".into()], &[]).unwrap();
        assert!(crate::args::validate_session_flags(&mismatch).is_err());
        assert_eq!(run_facts_profile(&mismatch, "p"), 2, "facts profile rejects an unpaired session route before loading sessions");
        let ok = crate::args::parse(&[
            "--session-header".into(), "x-opencode-session".into(),
            "--session-id".into(), "mem-locomo-conv-26".into(),
        ], &[]).unwrap();
        assert!(crate::args::validate_session_flags(&ok).is_ok());
    }

    /// Spawn a scenario-driven mock openai-compat HTTP server. `scenario` is a
    /// JSON array of step objects consumed one per POST (last step repeats):
    /// `{"kind":"valid"|"truncated"|"malformed"|"error", "status":int,
    ///   "pt":int, "ct":int, "retry_after":int?}`. Every request's temperature
    /// is appended to `log_path` for assertions.
    fn spawn_scenario_server(scenario: &str) -> (String, u16, std::process::Child, std::path::PathBuf) {
        // Unique-per-invocation directory: a bare nanosecond timestamp can
        // collide when parallel test threads start within one clock tick —
        // two servers then share a dir and one rewrites scenario_mock.py
        // while the other executes it, which is ETXTBSY ("Text file busy")
        // on Linux (observed in CI) even though close-before-exec is
        // otherwise race-free.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("capture-scenario-{}-{nanos}-{seq}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("requests.log");
        let server = write_exe(&dir, "scenario_mock.py", r#"#!/usr/bin/env python3
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
SCENARIO = json.loads(sys.argv[2])
LOG = sys.argv[3]
class H(BaseHTTPRequestHandler):
    n = 0
    def do_POST(self):
        type(self).n += 1
        n = type(self).n
        body = self.rfile.read(int(self.headers.get('content-length', '0')))
        req = json.loads(body)
        with open(LOG, 'a') as f:
            f.write(json.dumps({'temperature': req.get('temperature')}) + '\n')
        step = SCENARIO[min(n - 1, len(SCENARIO) - 1)]
        kind = step.get('kind', 'valid')
        status = step.get('status', 200)
        pt = step.get('pt', 2)
        ct = step.get('ct', 1)
        if kind == 'valid':
            content = json.dumps({'facts': []})
            data = json.dumps({'choices': [{'message': {'content': content}, 'finish_reason': 'stop'}], 'usage': {'prompt_tokens': pt, 'completion_tokens': ct}}).encode()
        elif kind == 'truncated':
            content = '{"facts": [{"subject": "Alice", "predicate": "liv'
            data = json.dumps({'choices': [{'message': {'content': content}, 'finish_reason': 'length'}], 'usage': {'prompt_tokens': pt, 'completion_tokens': ct}}).encode()
        elif kind == 'malformed':
            content = '{"facts": [EOF while parsing a string'
            data = json.dumps({'choices': [{'message': {'content': content}, 'finish_reason': 'stop'}], 'usage': {'prompt_tokens': pt, 'completion_tokens': ct}}).encode()
        elif kind == 'wrongshape':
            content = json.dumps({'notfacts': True})
            data = json.dumps({'choices': [{'message': {'content': content}, 'finish_reason': 'stop'}], 'usage': {'prompt_tokens': pt, 'completion_tokens': ct}}).encode()
        else:
            data = json.dumps({'error': {'message': 'server error'}}).encode()
        self.send_response(status)
        if 'retry_after' in step:
            self.send_header('Retry-After', str(step['retry_after']))
        self.send_header('content-type', 'application/json')
        self.send_header('content-length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def log_message(self, *args):
        pass
srv = HTTPServer(('127.0.0.1', 0), H)
with open(sys.argv[1], 'w') as pf:
    pf.write(str(srv.server_address[1]))
srv.serve_forever()
"#);
        let port_file = dir.join("port");
        let (port, child) = spawn_port_file_server(&server, &[scenario.to_string(), log_path.to_string_lossy().to_string()], &port_file);
        let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
        (url, port, child, log_path)
    }

    fn scenario_args() -> crate::args::Args {
        crate::args::parse(&["--model".into(), "mock-model".into()], &[]).unwrap()
    }

    fn scenario_session() -> SessionInput {
        SessionInput { session_id: "s".into(), occurred_at: "2026-01-02".into(), passages: vec![("p".into(), "Alice lives in Paris.".into())] }
    }

    fn logged_temperatures(log_path: &std::path::Path) -> Vec<f64> {
        std::fs::read_to_string(log_path).unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["temperature"].as_f64().unwrap())
            .collect()
    }

    #[test]
    fn openai_processor_retries_truncated_finish_reason_with_temperature_escape() {
        let (url, _port, mut child, log_path) = spawn_scenario_server(r#"[{"kind":"truncated","pt":5,"ct":3},{"kind":"valid","pt":7,"ct":2}]"#);
        let args = scenario_args();
        let (raw, calls, pt, ct) = openai_processor(&args, &url, &scenario_session()).unwrap();
        assert_eq!(raw, r#"{"facts": []}"#);
        assert_eq!(calls, 2);
        // Tokens accumulate transparently across both attempts.
        assert_eq!((pt, ct), (12, 5));
        // Attempt 0 deterministic, first content-fault retry at 0.2.
        assert_eq!(logged_temperatures(&log_path), vec![0.0, 0.2]);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn openai_processor_retries_malformed_extraction_json() {
        let (url, _port, mut child, log_path) = spawn_scenario_server(r#"[{"kind":"malformed"},{"kind":"valid"}]"#);
        let args = scenario_args();
        let (raw, calls, _pt, _ct) = openai_processor(&args, &url, &scenario_session()).unwrap();
        assert_eq!(raw, r#"{"facts": []}"#);
        assert_eq!(calls, 2);
        assert_eq!(logged_temperatures(&log_path), vec![0.0, 0.2]);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn openai_processor_persistent_content_faults_error_with_cause() {
        let (url, _port, mut child, log_path) = spawn_scenario_server(r#"[{"kind":"truncated"},{"kind":"malformed"},{"kind":"wrongshape"},{"kind":"malformed"}]"#);
        let args = scenario_args();
        let err = openai_processor(&args, &url, &scenario_session()).unwrap_err();
        assert!(err.message.contains("malformed extraction JSON"), "error must name the content fault, got: {err}");
        assert_eq!(logged_temperatures(&log_path).len(), 4, "all four attempts exhausted");
        // Temperature escape progression: 0 deterministic, then 0.2, then 0.4.
        assert_eq!(logged_temperatures(&log_path), vec![0.0, 0.2, 0.4, 0.4]);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn openai_processor_http_503_retry_keeps_temperature_zero() {
        let (url, _port, mut child, log_path) = spawn_scenario_server(r#"[{"kind":"error","status":503,"retry_after":0},{"kind":"valid"}]"#);
        let args = scenario_args();
        let (_raw, calls, _pt, _ct) = openai_processor(&args, &url, &scenario_session()).unwrap();
        assert_eq!(calls, 2);
        // HTTP 5xx is not a content fault: strictly deterministic retry.
        assert_eq!(logged_temperatures(&log_path), vec![0.0, 0.0]);
        let _ = child.kill();
        let _ = child.wait();
    }

}
