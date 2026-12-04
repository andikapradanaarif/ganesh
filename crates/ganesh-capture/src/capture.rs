//! Capture subcommands: build the tier-2 payload and persist it locally
//! BEFORE any delivery attempt (state captured_locally).

use crate::args::{parse, unknown_flag, Args};
use crate::flush::flush_spool;
use crate::spool::{fresh_event_id, now_iso, now_rfc3339, valid_event_id, write_event_atomic};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub(crate) fn capture_cmd(kind: &str, args: &[String]) -> i32 {
    let parsed = match parse(args, &[]) {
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

pub(crate) fn build_payload(kind: &str, a: &Args) -> Result<Value, String> {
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
                // Ambiguous capture input fails closed: preferring one and
                // silently dropping the other would record the WRONG memory
                // while reporting success.
                (Some(_), Some(_)) => return Err("--text and --text-file are mutually exclusive — exactly one is required".into()),
                (Some(t), None) => t.to_string(),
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

pub(crate) fn endpoint_for(kind: &str) -> Option<&'static str> {
    match kind {
        "checkpoint" => Some("/v1/checkpoints"),
        "lesson" => Some("/v1/lessons"),
        "evidence" => Some("/v1/evidence"),
        _ => None,
    }
}

