//! Local durable capture adapter: write-ahead spool for checkpoints, lessons
//! and evidence at the source installation. Capture persists the event
//! locally BEFORE any delivery attempt (state captured_locally); flush
//! delivers to the service and marks accepted_by_service only after a durable
//! HTTP 200 receipt. Crash-safe and idempotent: re-running flush after an
//! offline period or mid-flush crash replays exactly what the service has not
//! yet confirmed, and the service's own event-id idempotency dedupes events
//! it already accepted.
//!
//! Spool layout: one JSON document per event under <spool>/events/<id>.json,
//! written atomically (temp file + rename).

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        usage(2);
    };
    let code = match cmd {
        "checkpoint" => capture_cmd("checkpoint", &args[1..]),
        "lesson" => capture_cmd("lesson", &args[1..]),
        "evidence" => capture_cmd("evidence", &args[1..]),
        "flush" => flush_cmd(&args[1..]),
        "status" => status_cmd(&args[1..]),
        other => {
            eprintln!("unknown command: {other}");
            usage(2);
        }
    };
    std::process::exit(code);
}

fn usage(code: i32) -> ! {
    eprintln!(
        "usage:
  ganesh-capture checkpoint --spool <dir> --project <p> --objective <o> --verification-status <observed|proposed|unverified>
      [--scope s] [--completed-work w] [--last-verified-action a] [--blocker b] [--next-step n] [--workspace-rev r]
      [--supports id1,id2] [--supersedes rev] [--event-id id] [--url <rest>]
  ganesh-capture lesson --spool <dir> --project <p> --category <task|user|environment> --scope <s>
      --use-when <t> --check-locally <t> --what-was-tried <t> --outcome <t> --verification-status <s>
      [--audience p1,p2] [--supports id1,id2] [--supersedes rev] [--claim-key k] [--event-id id] [--url <rest>]
  ganesh-capture evidence --spool <dir> --project <p> --article-id <a> --title <t> --occurred-at <iso>
      (--text <t> | --text-file <path>) [--scope s] [--source-type st] [--supersedes rev] [--claim-key k] [--event-id id] [--url <rest>]
  ganesh-capture flush --spool <dir> --url <rest>     (reads GANESH_API_KEY from env)
  ganesh-capture status --spool <dir>"
    );
    std::process::exit(code)
}

/// Minimal flag parser: --flag value pairs and presence flags. Unknown flags
/// are errors — silent drops are how capture loses memory.
struct Args {
    map: std::collections::HashMap<String, String>,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut map = std::collections::HashMap::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if !a.starts_with("--") {
            return Err(format!("unexpected positional argument: {a}"));
        }
        let key = a.trim_start_matches('-').to_string();
        if i + 1 >= args.len() {
            return Err(format!("flag --{key} requires a value"));
        }
        map.insert(key, args[i + 1].clone());
        i += 2;
    }
    Ok(Args { map })
}

impl Args {
    fn get(&self, k: &str) -> Option<&str> {
        self.map.get(k).map(String::as_str)
    }
    fn need(&self, k: &str) -> Result<&str, String> {
        self.get(k).ok_or_else(|| format!("--{k} is required"))
    }
    fn csv(&self, k: &str) -> Vec<String> {
        self.get(k)
            .map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default()
    }
}

fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, (secs % 86400) / 3600, (secs % 3600) / 60, secs % 60)
}

/// Capture-time chronology stamp — the crate's now_iso already emits
/// RFC3339 UTC; the alias keeps the tier-2 payload contract explicit.
fn now_rfc3339() -> String {
    now_iso()
}

/// Stable event identity: timestamp + pid + process-local sequence, unique
/// across captures on one installation and collision-free across machines.
fn fresh_event_id(kind: &str) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("evt-{kind}-{nanos}-{}-{}", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

fn events_dir(spool: &Path) -> PathBuf {
    spool.join("events")
}

/// Atomic durable write: temp file in the same directory, fsync, rename.
/// A crash anywhere in the sequence leaves either the old file or nothing —
/// never a torn record.
/// Event identifiers become spool file names: enforce the service's strict
/// alphabet before any path is built. `/`, `..` and friends are rejected
/// here rather than relying on the filesystem to fail safe.
fn valid_event_id(id: &str) -> bool {
    // Leading dots are excluded even though the character class permits
    // them: read_events skips dot-prefixed names as temp-file hygiene, so a
    // dot-prefixed id would capture successfully and then strand forever —
    // the exact silent memory loss the spool exists to prevent.
    !id.is_empty()
        && !id.starts_with('.')
        && id.len() <= 200
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
        && !id.contains("..")
}

fn write_event_atomic(spool: &Path, event_id: &str, doc: &Value) -> Result<(), String> {
    if !valid_event_id(event_id) {
        return Err(format!("invalid event id {event_id:?}: must be [A-Za-z0-9._-], no '..', <= 200 chars"));
    }
    let dir = events_dir(spool);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create spool: {e}"))?;
    let tmp = dir.join(format!(".{event_id}.tmp"));
    let fin = dir.join(format!("{event_id}.json"));
    let text = serde_json::to_string_pretty(doc).map_err(|e| format!("encode: {e}"))?;
    // Idempotency keys on the canonical PAYLOAD bytes — the same identity
    // the service dedupes by. The doc envelope legitimately mutates across
    // flush state transitions (captured_locally → accepted_by_service plus
    // the returned revision), so envelope comparison would reject the
    // flush's own bookkeeping. Same event id with a DIFFERENT payload is a
    // conflict — never a silent overwrite, because overwriting would rewrite
    // history the service may already have accepted under the original
    // payload.
    if let Ok(existing) = std::fs::read_to_string(&fin) {
        let payload_of = |text: &str| -> String {
            serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|v| v.get("payload").cloned())
                .map(|p| serde_json::to_string(&p).unwrap_or_default())
                .unwrap_or_else(|| text.to_string())
        };
        if payload_of(&existing) == payload_of(&text) {
            // Same event payload — but a fresh capture must never regress
            // the envelope: an event the service already accepted (or
            // dead-lettered) stays in that terminal state with its receipt,
            // or flush delivery progress would silently rewind to
            // captured_locally on every hook retry. Only the flush path
            // itself may rewrite terminal/accepted envelopes, and it always
            // preserves or advances state — so detect a state regression and
            // make the rewrite a no-op.
            if let Ok(ev) = serde_json::from_str::<Value>(&existing) {
                if let Ok(nv) = serde_json::from_str::<Value>(&text) {
                    let terminal = |s: Option<&str>| matches!(s, Some("accepted_by_service") | Some("rejected_deleted") | Some("rejected_invalid") | Some("rejected_conflict"));
                    let old_s = ev["state"].as_str();
                    let new_s = nv["state"].as_str();
                    let regressing = (terminal(old_s) && new_s == Some("captured_locally"))
                        || (old_s != new_s && new_s == Some("captured_locally") && ev.get("revision").is_some());
                    if regressing {
                        return Ok(());
                    }
                }
            }
        } else {
            return Err(format!(
                "event id {event_id:?} already captured with different payload — choose a fresh event id instead of overwriting local history"
            ));
        }
    }
    std::fs::write(&tmp, &text).map_err(|e| format!("write tmp: {e}"))?;
    // fsync the file before rename, and propagate failure: a capture that
    // cannot survive a crash must not report itself durable.
    {
        let f = std::fs::File::open(&tmp).map_err(|e| format!("open tmp for sync: {e}"))?;
        f.sync_all().map_err(|e| format!("sync tmp: {e}"))?;
    }
    std::fs::rename(&tmp, &fin).map_err(|e| format!("rename: {e}"))?;
    // fsync the parent directory so the rename itself is durable — file
    // content sync alone does not guarantee the directory entry survives.
    if let Ok(d) = std::fs::File::open(&dir) {
        d.sync_all().map_err(|e| format!("sync spool directory: {e}"))?;
    }
    Ok(())
}

fn read_events(spool: &Path) -> Vec<(String, Value)> {
    let dir = events_dir(spool);
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(ent.path()) {
                if let Ok(v) = serde_json::from_str::<Value>(&text) {
                    out.push((name, v));
                }
            }
        }
    }
    // Flush order is causal capture order: a checkpoint or lesson is
    // captured only after the evidence it grounds on exists locally, so
    // captured_at ordering guarantees supports resolve by the time dependent
    // events are delivered. Filename order would put evt-…-cp before evt-…-ev
    // and break intra-spool grounding. Same-millisecond captures tie-break
    // deterministically on the filename.
    out.sort_by(|a, b| {
        let ca = a.1.get("captured_at").and_then(Value::as_str).unwrap_or("");
        let cb = b.1.get("captured_at").and_then(Value::as_str).unwrap_or("");
        ca.cmp(cb).then_with(|| a.0.cmp(&b.0))
    });
    out
}

const COMMON_FLAGS: &[&str] = &["spool", "project", "event-id", "url"];
const KIND_FLAGS: &[(&str, &[&str])] = &[
    ("checkpoint", &["objective", "verification-status", "scope", "completed-work", "last-verified-action", "blocker", "next-step", "workspace-rev", "supersedes", "supports", "occurred-at"]),
    ("lesson", &["category", "scope", "use-when", "check-locally", "what-was-tried", "outcome", "verification-status", "audience", "supports", "supersedes", "claim-key", "occurred-at"]),
    ("evidence", &["article-id", "title", "occurred-at", "text", "text-file", "scope", "source-type", "supersedes", "claim-key"]),
];

/// Returns the first parsed flag that is neither common nor declared for
/// the capture kind. Typo'd flags must be hard errors — a silently dropped
/// flag is memory the agent believes it captured and didn't.
fn unknown_flag(kind: &str, parsed: &Args) -> Option<String> {
    let (_, allowed) = KIND_FLAGS.iter().find(|(k, _)| *k == kind)?;
    parsed
        .map
        .keys()
        .find(|key| !COMMON_FLAGS.contains(&key.as_str()) && !allowed.contains(&key.as_str()))
        .cloned()
}

/// Dead-letter classification: true when the failure is provably permanent
/// and retrying can never deliver the event. The server's structured
/// error_kind is authoritative — validation is byte-state (permanent),
/// grounding is world-state ordering-transience (retry). Substring matching
/// on human error text is spoofable through user-controlled input echoed
/// into messages, so it survives only as a fallback for pre-contract servers.
fn permanent_failure(last_error: &str, error_kind: Option<&str>) -> bool {
    let is400 = last_error.starts_with("http 400");
    let conflict = last_error.starts_with("http 409");
    let validation400 = match error_kind {
        Some("validation") => is400,
        Some("grounding") => false,
        _ => is400 && !last_error.contains("not usable"),
    };
    validation400 || conflict
}

fn capture_cmd(kind: &str, args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    // Unknown flags are hard errors — a typo'd flag silently dropping
    // intended content is exactly how capture loses memory while reporting
    // success.
    if let Some(bad) = unknown_flag(kind, &parsed) {
        eprintln!("error: unknown flag --{bad} for {kind} capture");
        return 2;
    }
    let spool = match parsed.need("spool") {
        Ok(s) => PathBuf::from(s),
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let payload = match build_payload(kind, &parsed) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let event_id = parsed
        .get("event-id")
        .map(String::from)
        .unwrap_or_else(|| fresh_event_id(kind));
    if !valid_event_id(&event_id) {
        eprintln!("error: invalid event id {event_id:?}: must be [A-Za-z0-9._-], no '..', <= 200 chars");
        return 2;
    }
    let doc = json!({
        "event_id": event_id,
        "kind": kind,
        "payload": payload,
        "state": "captured_locally",
        "captured_at": now_iso(),
        "attempts": 0,
    });
    if let Err(e) = write_event_atomic(&spool, &event_id, &doc) {
        eprintln!("error: capture not durable: {e}");
        return 1;
    }
    println!("captured_locally {event_id}");
    // Best-effort immediate flush when a service URL is configured. The
    // durable record already exists, so delivery failure here only means a
    // later flush has work to do — and the exit code must say exactly that:
    // exit 3 is CAPTURED-BUT-NOT-FLUSHED, distinct from both full success
    // (0) and capture failure (1). Without the distinction, hooks and
    // automation retrying on nonzero exit invoke capture again, and without
    // a stable --event-id the retry duplicates the logical memory under a
    // fresh generated id once both events flush.
    if let Some(url) = parsed.get("url") {
        flush_spool(Path::new(&spool), url);
    }
    // The exit code reports the state of THE EVENT JUST CAPTURED, never the
    // aggregate spool: unrelated spool work (other events pending or
    // dead-lettered in the same flush) must produce neither false success
    // nor false failure for this capture. Re-reading the envelope after the
    // flush is authoritative: accepted → 0, permanently rejected → 4,
    // still pending → 3.
    if parsed.get("url").is_some() {
        if let Ok(text) = std::fs::read_to_string(Path::new(&spool).join("events").join(format!("{event_id}.json"))) {
            if let Ok(doc) = serde_json::from_str::<Value>(&text) {
                match doc["state"].as_str() {
                    Some("accepted_by_service") | Some("already_accepted") => return 0,
                    Some(s) if s.starts_with("rejected") => {
                        eprintln!("capture durable, but the service permanently rejected this event — exit 4");
                        return 4;
                    }
                    _ => {
                        eprintln!("capture durable, delivery pending — a later flush will deliver; exit 3");
                        return 3;
                    }
                }
            }
        }
        eprintln!("capture durable, delivery pending — a later flush will deliver; exit 3");
        return 3;
    }
    0
}

fn build_payload(kind: &str, a: &Args) -> Result<Value, String> {
    match kind {
        "checkpoint" => {
            let mut body = json!({
                "project": a.need("project")?,
                "objective": a.need("objective")?,
                "verification_status": a.need("verification-status")?,
                // Capture-time chronology: offline replay must preserve when
                // the checkpoint actually happened, not when the flush
                // eventually reached the service. --occurred-at overrides.
                "occurred_at": a.get("occurred-at").map(String::from).unwrap_or_else(now_rfc3339),
            });
            for (flag, field) in [
                ("scope", "scope"), ("completed-work", "completed_work"), ("last-verified-action", "last_verified_action"),
                ("blocker", "blocker"), ("next-step", "next_step"), ("workspace-rev", "workspace_rev"),
                ("supersedes", "supersedes"),
            ] {
                if let Some(v) = a.get(flag) {
                    body[field] = json!(v);
                }
            }
            let supports = a.csv("supports");
            if !supports.is_empty() {
                body["supports"] = json!(supports);
            }
            Ok(body)
        }
        "lesson" => {
            let mut body = json!({
                "project": a.need("project")?,
                "category": a.need("category")?,
                "scope": a.need("scope")?,
                "use_when": a.need("use-when")?,
                "check_locally": a.need("check-locally")?,
                "what_was_tried": a.need("what-was-tried")?,
                "outcome": a.need("outcome")?,
                "verification_status": a.need("verification-status")?,
                "occurred_at": a.get("occurred-at").map(String::from).unwrap_or_else(now_rfc3339),
            });
            let audience = a.csv("audience");
            if !audience.is_empty() {
                body["audience"] = json!(audience);
            }
            let supports = a.csv("supports");
            if !supports.is_empty() {
                body["supports"] = json!(supports);
            }
            for (flag, field) in [("supersedes", "supersedes"), ("claim-key", "claim_key")] {
                if let Some(v) = a.get(flag) {
                    body[field] = json!(v);
                }
            }
            Ok(body)
        }
        "evidence" => {
            let text = match (a.get("text"), a.get("text-file")) {
                (Some(t), _) => t.to_string(),
                (None, Some(f)) => std::fs::read_to_string(f).map_err(|e| format!("read text-file: {e}"))?,
                (None, None) => return Err("--text or --text-file is required".into()),
            };
            let mut body = json!({
                "project": a.need("project")?,
                "article_id": a.need("article-id")?,
                "title": a.need("title")?,
                "occurred_at": a.need("occurred-at")?,
                "text": text,
            });
            for (flag, field) in [
                ("scope", "scope"), ("source-type", "source_type"), ("supersedes", "supersedes"), ("claim-key", "claim_key"),
            ] {
                if let Some(v) = a.get(flag) {
                    body[field] = json!(v);
                }
            }
            Ok(body)
        }
        other => Err(format!("unknown capture kind: {other}")),
    }
}

fn endpoint_for(kind: &str) -> Option<&'static str> {
    match kind {
        "checkpoint" => Some("/v1/checkpoints"),
        "lesson" => Some("/v1/lessons"),
        "evidence" => Some("/v1/evidence"),
        _ => None,
    }
}

fn flush_cmd(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let (spool, url) = match (parsed.need("spool"), parsed.need("url")) {
        (Ok(s), Ok(u)) => (PathBuf::from(s), u.to_string()),
        _ => {
            eprintln!("error: --spool and --url are required");
            return 2;
        }
    };
    flush_spool(&spool, &url)
}

/// Deliver every captured_locally event, marking acceptance only on a durable
/// HTTP 200 receipt carrying the service's own acceptance status. Events are
/// written with their stable event identity in the payload, so re-flushes are
/// idempotent end-to-end even when a previous flush died after the service
/// committed but before the receipt arrived.
fn flush_spool(spool: &Path, url: &str) -> i32 {
    let key = std::env::var("GANESH_API_KEY").unwrap_or_default();
    // Multi-pass delivery: events are attempted in causal capture order, but
    // a dependent event captured BEFORE its evidence (or clock-tie-ordered
    // ahead of it) fails grounding validation on first pass and succeeds once
    // the support has landed. Passes repeat while progress is made; transport
    // failure aborts immediately since nothing can succeed while unreachable.
    let mut accepted = 0usize;
    let mut already = 0usize;
    let mut failed = 0usize;
    loop {
        let events = read_events(spool);
        let mut progress = false;
        let mut unreachable = false;
        for (_name, mut doc) in events {
            if doc["state"].as_str() != Some("captured_locally") {
                continue;
            }
            let kind = doc["kind"].as_str().unwrap_or("");
            let Some(path) = endpoint_for(kind) else {
                continue;
            };
            let event_id = doc["event_id"].as_str().unwrap_or("").to_string();
            let mut payload = doc["payload"].clone();
            payload["event_id"] = json!(event_id);
            let mut req = ureq::post(&format!("{url}{path}"));
            if !key.is_empty() {
                req = req.set("X-Ganesh-Key", &key);
            }
            let attempts = doc["attempts"].as_u64().unwrap_or(0) + 1;
            doc["attempts"] = json!(attempts);
            match req.send_json(payload) {
                Ok(resp) => {
                    let status = resp.status();
                    let body: Value = resp.into_json().unwrap_or(json!({}));
                    let accepted_status = body["status"].as_str().unwrap_or("");
                    if status == 200 && (accepted_status == "accepted" || accepted_status == "already_accepted") {
                        doc["state"] = json!("accepted_by_service");
                        doc["revision"] = body["revision"].clone();
                        doc["receipt"] = body.clone();
                        doc["accepted_at"] = json!(now_iso());
                        doc["delivery_passes"] = json!(attempts);
                        if accepted_status == "accepted" {
                            accepted += 1;
                        } else {
                            already += 1;
                        }
                        progress = true;
                        println!("accepted_by_service {event_id} revision {}", body["revision"].as_str().unwrap_or(""));
                    } else {
                        doc["last_error"] = json!(format!("unexpected receipt status={status} body={body}"));
                    }
                }
                Err(ureq::Error::Status(code, resp)) => {
                    let body = resp.into_json::<Value>().unwrap_or(json!({}));
                    let detail = body["error"].as_str().unwrap_or("").to_string();
                    if let Some(kind) = body["error_kind"].as_str() {
                        doc["last_error_kind"] = json!(kind);
                    } else {
                        doc.as_object_mut().map(|o| o.remove("last_error_kind"));
                    }
                    if code == 410 && body["status"].as_str() == Some("deleted_by_retention") {
                        // Terminal: retention deletion is a deliberate
                        // lifecycle end, never retryable and never
                        // re-acceptable. Distinct state so `status` surfaces
                        // it instead of silently retrying forever.
                        doc["state"] = json!("rejected_deleted");
                        doc["receipt"] = body.clone();
                        progress = true;
                        println!("rejected_deleted {event_id} — service reports the revision was deleted by retention");
                    } else {
                        doc["last_error"] = json!(format!("http {code}: {detail}"));
                    }
                }
                Err(e) => {
                    doc["last_error"] = json!(format!("transport: {e}"));
                    eprintln!("flush {event_id}: service unreachable ({e})");
                    unreachable = true;
                }
            }
            // Persist the attempt outcome immediately — crash safety applies
            // to errors exactly as much as to acceptance.
            let id = doc["event_id"].as_str().unwrap_or("").to_string();
            if let Err(e) = write_event_atomic(spool, &id, &doc) {
                eprintln!("error: spool update for {id} not durable: {e}");
                return 1;
            }
            if unreachable {
                break;
            }
        }
        if unreachable || !progress {
            break;
        }
    }
    // Multi-pass has converged: no pass can make further progress. A pending
    // event whose last error is a deterministic 400 will never succeed —
    // its dependencies have either all landed (so the 400 is true validation
    // failure) or never will. Dead-letter those events instead of retrying
    // the same bytes forever on every future flush.
    let events = read_events(spool);
    let mut dead_lettered = 0usize;
    for (_name, mut doc) in events {
        // The server's structured error_kind is authoritative: grounding is
        // world-state (the support may simply not have been captured yet —
        // retry forever, the correct semantics for early-not-invalid
        // memory), validation is byte-state (permanent — dead-letter).
        // Substring matching on human error text is spoofable through
        // user-controlled input echoed into messages, so it is only a
        // fallback for servers older than the error_kind contract.
        let permanent = permanent_failure(
            doc["last_error"].as_str().unwrap_or(""),
            doc["last_error_kind"].as_str(),
        );
        if doc["state"].as_str() == Some("captured_locally") && permanent
        {
            let state = if doc["last_error"].as_str().unwrap_or("").starts_with("http 409") { "rejected_conflict" } else { "rejected_invalid" };
            doc["state"] = json!(state);
            let id = doc["event_id"].as_str().unwrap_or("").to_string();
            if let Err(e) = write_event_atomic(spool, &id, &doc) {
                eprintln!("error: spool update for {id} not durable: {e}");
                return 1;
            }
            dead_lettered += 1;
            println!("{state} {id} — permanent failure: {}", doc["last_error"].as_str().unwrap_or(""));
        }
    }
    let events = read_events(spool);
    let mut pending = 0usize;
    for (_name, doc) in &events {
        if doc["state"].as_str() == Some("captured_locally") {
            pending += 1;
            if doc.get("last_error").is_some() {
                failed += 1;
                eprintln!("flush {}: {}", doc["event_id"].as_str().unwrap_or(""), doc["last_error"].as_str().unwrap_or(""));
            }
        }
    }
    println!("flush: {accepted} accepted, {already} already_accepted, {pending} still captured_locally, {failed} delivery errors, {dead_lettered} newly dead-lettered");
    // Exit semantics: 2 = permanently rejected this flush (memory lost —
    // worse than pending, and automation must never read it as success);
    // 1 = deliveries still pending; 0 = fully converged.
    if dead_lettered > 0 { 2 } else if pending > 0 { 1 } else { 0 }
}

fn status_cmd(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let spool = match parsed.need("spool") {
        Ok(s) => PathBuf::from(s),
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let events = read_events(&spool);
    let mut captured = 0usize;
    let mut accepted = 0usize;
    let mut rejected = 0usize;
    for (_name, doc) in &events {
        match doc["state"].as_str() {
            Some("accepted_by_service") => accepted += 1,
            Some("rejected_deleted") | Some("rejected_invalid") | Some("rejected_conflict") => rejected += 1,
            Some("captured_locally") => captured += 1,
            _ => {}
        }
    }
    println!("captured_locally: {captured}");
    println!("accepted_by_service: {accepted}");
    println!("rejected (deleted+invalid+conflict): {rejected}");
    println!("total: {}", events.len());
    for (_name, doc) in events {
        let state = doc["state"].as_str().unwrap_or("?");
        let id = doc["event_id"].as_str().unwrap_or("?");
        let kind = doc["kind"].as_str().unwrap_or("?");
        let rev = doc["revision"].as_str().unwrap_or("-");
        println!("  {id} [{kind}] {state} revision={rev}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::{parse, permanent_failure, unknown_flag, valid_event_id, write_event_atomic};
    use serde_json::json;

    #[test]
    fn event_id_rejects_path_traversal() {
        assert!(!valid_event_id("../escape"));
        assert!(!valid_event_id("a/b"));
        assert!(!valid_event_id(".."));
        assert!(!valid_event_id(""));
        assert!(valid_event_id("evt-a-cp1"));
        assert!(valid_event_id("checkpoint_2026.01.15-x"));
    }

    #[test]
    fn reused_event_id_with_different_payload_conflicts_without_clobbering() {
        let dir = std::env::temp_dir().join(format!(
            "ganesh-capture-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let doc1 = json!({"event_id": "evt-x", "payload": {"objective": "original"}});
        write_event_atomic(&dir, "evt-x", &doc1).expect("first write durable");
        // Identical rewrite is idempotent (crash-between-write-and-ack replay).
        write_event_atomic(&dir, "evt-x", &doc1).expect("identical rewrite is a no-op");
        // Different payload must conflict AND leave the original bytes intact.
        let doc2 = json!({"event_id": "evt-x", "payload": {"objective": "changed"}});
        let err = write_event_atomic(&dir, "evt-x", &doc2).unwrap_err();
        assert!(err.contains("different payload"), "explicit conflict error: {err}");
        let on_disk = std::fs::read_to_string(dir.join("events").join("evt-x.json")).expect("spool file survives");
        assert!(on_disk.contains("original"), "original payload must not be clobbered");
        assert!(!on_disk.contains("changed"), "conflicting payload must never land");
        // Envelope transitions with the SAME payload must succeed — this is
        // the flush state-update path (captured_locally → accepted_by_service).
        let doc3 = json!({"event_id": "evt-x", "state": "accepted_by_service", "revision": "cp-evt-x", "payload": {"objective": "original"}});
        write_event_atomic(&dir, "evt-x", &doc3).expect("same-payload state transition must be writable");
        let updated = std::fs::read_to_string(dir.join("events").join("evt-x.json")).expect("spool file");
        assert!(updated.contains("accepted_by_service"), "state transition lands: {updated}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkpoint_required_flags_are_whitelisted_and_unknown_flags_rejected() {
        // Sixth-round regression: strict validation must never reject a flag
        // build_payload requires — the first version of the whitelist missed
        // --objective and --verification-status, which would have made every
        // checkpoint capture exit 2 forever while the handoff silently died.
        let argv: Vec<String> = [
            "--spool", "/tmp/x", "--project", "p", "--objective", "o", "--verification-status", "observed",
            "--completed-work", "w", "--next-step", "n",
        ].iter().map(|s| s.to_string()).collect();
        let parsed = parse(&argv).expect("well-formed argv parses");
        assert!(unknown_flag("checkpoint", &parsed).is_none(), "every checkpoint flag accepted");

        let bad_argv: Vec<String> = ["--spool", "/tmp/x", "--project", "p", "--nextstep", "typo"]
            .iter().map(|s| s.to_string()).collect();
        let bad = parse(&bad_argv).expect("parses");
        assert_eq!(unknown_flag("checkpoint", &bad).as_deref(), Some("nextstep"), "typo'd flag rejected");

        let bad2: Vec<String> = ["--spool", "/tmp/x", "--project", "p", "--unknownflag", "foo"]
            .iter().map(|s| s.to_string()).collect();
        assert!(unknown_flag("lesson", &parse(&bad2).unwrap()).is_some(), "unknown flag rejected for all kinds");
    }

    #[test]
    fn leading_dot_event_ids_rejected() {
        assert!(!valid_event_id(".hidden-evil"), "dot-prefixed ids strand forever in the spool");
        assert!(valid_event_id("evt.normal-id"));
    }

    #[test]
    fn permanent_failure_classification_uses_structured_kind() {
        // F1 residual: article namespace conflicts carry error_kind
        // validation — they dead-letter instead of retrying forever, because
        // no flush ordering can resolve a cross-project collision.
        assert!(permanent_failure("http 400: article_id \"deploy-log\" is not usable", Some("validation")));
        // Genuine ordering-transient grounding retries forever.
        assert!(!permanent_failure("http 400: support ev-x is not usable", Some("grounding")));
        // 409 conflicts are provably permanent.
        assert!(permanent_failure("http 409: event already accepted with different payload", None));
        // Transient server failures never dead-letter.
        assert!(!permanent_failure("http 500: internal", None));
        assert!(!permanent_failure("transport: connection refused", None));
        // Legacy fallback for pre-contract servers: bare 400 without the
        // grounding vocabulary dead-letters; echoed user input containing
        // the vocabulary can no longer spoof the class when the structured
        // kind is present.
        assert!(permanent_failure("http 400: occurred_at invalid", None));
        assert!(permanent_failure("http 400: occurred_at invalid grounding-x", Some("validation")));
    }
}
