//! Flush and status subcommands: multi-pass delivery of spooled events to
//! the service, and local spool inspection.

use crate::args::{parse, permanent_failure};
use crate::capture::endpoint_for;
use crate::spool::{now_iso, read_events, write_event_atomic};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub(crate) fn flush_cmd(args: &[String]) -> i32 {
    let parsed = match parse(args, &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    // Unknown flags are hard exit-2 errors everywhere in this crate: a
    // mistyped --url/--spool override silently ignored in favor of the
    // environment is exactly the operational ambiguity the convention
    // exists to prevent.
    for flag in parsed.map.keys() {
        if !["spool", "url"].contains(&flag.as_str()) {
            eprintln!("error: unknown flag --{flag} for flush");
            return 2;
        }
    }
    // Daily-driver contract: init writes GANESH_SPOOL_DIR/GANESH_REST_URL
    // into agent.env precisely so routine flush needs no flags. Explicit
    // flags still win over the environment.
    let spool = parsed.get("spool").map(str::to_string).or_else(|| std::env::var("GANESH_SPOOL_DIR").ok());
    let url = parsed.get("url").map(str::to_string).or_else(|| std::env::var("GANESH_REST_URL").ok());
    let (spool, url) = match (spool, url) {
        (Some(s), Some(u)) => (PathBuf::from(s), u),
        _ => {
            eprintln!("error: --spool and --url are required (or GANESH_SPOOL_DIR/GANESH_REST_URL in the environment)");
            return 2;
        }
    };
    flush_spool(&spool, &url)
}


/// THE acceptance contract, shared by spool flush and consolidate's direct
/// mode: exactly HTTP 200, an explicit accepted/already_accepted status, a
/// non-empty revision, and an event_id echoing the event just delivered.
/// Anything less is not proof the write landed — acceptance state is
/// terminal, so a partial or mismatched receipt must never retire an event:
/// retirement without proof is silent memory loss with a success-shaped
/// receipt. Returns the acceptance status string on success.
pub(crate) fn validate_acceptance_receipt(http_status: u16, body: &Value, event_id: &str) -> Result<String, String> {
    if http_status != 200 {
        return Err(format!("http status {http_status}, expected exactly 200"));
    }
    let status = body["status"].as_str().unwrap_or("");
    if status != "accepted" && status != "already_accepted" {
        return Err(format!("receipt missing explicit acceptance status (got {status:?})"));
    }
    if body["revision"].as_str().unwrap_or("").is_empty() {
        return Err("receipt missing non-empty revision".to_string());
    }
    match body["event_id"].as_str() {
        Some(echo) if echo == event_id => {}
        other => {
            return Err(format!("receipt event_id mismatch (got {}, expected {event_id:?})", other.map(|s| format!("{s:?}")).unwrap_or_else(|| "<missing>".into())))
        }
    }
    Ok(status.to_string())
}

/// Deliver every captured_locally event, marking acceptance only on a durable
/// HTTP 200 receipt carrying the service's own acceptance status. Events are
/// written with their stable event identity in the payload, so re-flushes are
/// idempotent end-to-end even when a previous flush died after the service
/// committed but before the receipt arrived.
/// A base URL configured with a trailing slash — the natural way to write
/// one — otherwise concatenates into `//v1/evidence`, which the server
/// answers as 404 rather than the write endpoint; and since 404 is neither
/// validation-400 nor conflict-409 the event would retry forever. Trimming
/// at the delivery choke points covers both the --url flag and the env var.
pub(crate) fn normalize_base_url(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

pub(crate) fn flush_spool(spool: &Path, url: &str) -> i32 {
    let url = &normalize_base_url(url);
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
        let events = read_events(spool).events;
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
                    // Receipt validation is the strict contract shared with
                    // consolidate's direct mode. accepted_by_service is
                    // TERMINAL — a confused or mismatched endpoint answering
                    // 200 with a partial receipt must never silently retire
                    // the event, because retirement is exactly silent memory
                    // loss.
                    if validate_acceptance_receipt(status, &body, &event_id).is_ok() {
                        doc["state"] = json!("accepted_by_service");
                        doc["revision"] = body["revision"].clone();
                        doc["receipt"] = body.clone();
                        doc["accepted_at"] = json!(now_iso());
                        doc["delivery_passes"] = json!(attempts);
                        // last_error means what it says: the LAST outcome
                        // was acceptance, so errors from earlier failed
                        // attempts must not survive in the durable record —
                        // a permanently stale "last" error is a lie about
                        // the event's final state.
                        if let Some(o) = doc.as_object_mut() {
                            o.remove("last_error");
                            o.remove("last_error_kind");
                        }
                        if accepted_status == "accepted" {
                            accepted += 1;
                        } else {
                            already += 1;
                        }
                        progress = true;
                        println!("accepted_by_service {event_id} revision {}", body["revision"].as_str().unwrap_or(""));
                    } else {
                        // Failing the receipt contract is never terminal —
                        // retry forever rather than lose the memory, because
                        // only a REAL ganesh receipt can prove the write
                        // landed.
                        let why = validate_acceptance_receipt(status, &body, &event_id).err().unwrap_or_default();
                        doc["last_error"] = json!(format!("malformed acceptance receipt: {why}"));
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
    let events = read_events(spool).events;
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
    let scan = read_events(spool);
    let events = scan.events;
    let corrupt = scan.corrupt;
    for c in &corrupt {
        eprintln!("corrupt spool entry: {c}");
    }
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
    println!("flush: {accepted} accepted, {already} already_accepted, {pending} still captured_locally, {failed} delivery errors, {dead_lettered} newly dead-lettered, {} corrupt entries", corrupt.len());
    // Exit semantics: 2 = memory-loss-class condition (permanent rejection
    // this flush, or corrupt spool entries that are neither deliverable nor
    // retrievable — automation must never read either as success);
    // 1 = deliveries still pending; 0 = fully converged.
    if dead_lettered > 0 || !corrupt.is_empty() { 2 } else if pending > 0 { 1 } else { 0 }
}

pub(crate) fn status_cmd(args: &[String]) -> i32 {
    let parsed = match parse(args, &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    // Same strict convention as flush: unknown flags are exit-2 hard errors.
    for flag in parsed.map.keys() {
        if flag != "spool" {
            eprintln!("error: unknown flag --{flag} for status");
            return 2;
        }
    }
    let spool = parsed.get("spool").map(str::to_string).or_else(|| std::env::var("GANESH_SPOOL_DIR").ok());
    let spool = match spool {
        Some(s) => PathBuf::from(s),
        None => {
            eprintln!("error: --spool is required (or GANESH_SPOOL_DIR in the environment)");
            return 2;
        }
    };
    let scan = read_events(&spool);
    let events = scan.events;
    for c in &scan.corrupt {
        eprintln!("corrupt spool entry: {c}");
    }
    if !scan.corrupt.is_empty() {
        eprintln!("error: {} corrupt spool entr(ies) — these events are invisible to flush and need operator attention", scan.corrupt.len());
    }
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
    println!("corrupt: {}", scan.corrupt.len());
    for (_name, doc) in events {
        let state = doc["state"].as_str().unwrap_or("?");
        let id = doc["event_id"].as_str().unwrap_or("?");
        let kind = doc["kind"].as_str().unwrap_or("?");
        let rev = doc["revision"].as_str().unwrap_or("-");
        println!("  {id} [{kind}] {state} revision={rev}");
    }
    if scan.corrupt.is_empty() { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use crate::args::{parse, permanent_failure, unknown_flag};
    use crate::spool::{valid_event_id, write_event_atomic};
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
        let parsed = parse(&argv, &[]).expect("well-formed argv parses");
        assert!(unknown_flag("checkpoint", &parsed).is_none(), "every checkpoint flag accepted");

        let bad_argv: Vec<String> = ["--spool", "/tmp/x", "--project", "p", "--nextstep", "typo"]
            .iter().map(|s| s.to_string()).collect();
        let bad = parse(&bad_argv, &[]).expect("parses");
        assert_eq!(unknown_flag("checkpoint", &bad).as_deref(), Some("nextstep"), "typo'd flag rejected");

        let bad2: Vec<String> = ["--spool", "/tmp/x", "--project", "p", "--unknownflag", "foo"]
            .iter().map(|s| s.to_string()).collect();
        assert!(unknown_flag("lesson", &parse(&bad2, &[]).unwrap()).is_some(), "unknown flag rejected for all kinds");
    }

    #[test]
    fn leading_dot_event_ids_rejected() {
        assert!(!valid_event_id(".hidden-evil"), "dot-prefixed ids strand forever in the spool");
        assert!(valid_event_id("evt.normal-id"));
    }

    #[test]
    fn capture_seq_orders_writes_causally_despite_anti_causal_filenames() {
        // Round-6 finding: second-precision captured_at ties on every
        // consolidation batch, and the alphabetical tie-break is anti-causal
        // (cnc- checkpoint BEFORE cne- evidence). The explicit capture_seq
        // — not timestamps — must carry the causal invariant.
        let dir = std::env::temp_dir().join(format!(
            "ganesh-seq-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        // Write in causal order — evidence first — with filenames designed
        // to sort anti-causally alphabetically and identical timestamps.
        let ev = serde_json::json!({"event_id": "cne-x-ev", "kind": "evidence", "payload": {"text": "e"}, "captured_at": "2026-01-01T00:00:00Z"});
        let cp = serde_json::json!({"event_id": "cnc-x-cp", "kind": "checkpoint", "payload": {"objective": "o"}, "captured_at": "2026-01-01T00:00:00Z"});
        crate::spool::write_event_atomic(&dir, "cne-x-ev", &ev).unwrap();
        crate::spool::write_event_atomic(&dir, "cnc-x-cp", &cp).unwrap();
        // capture_seq assigned monotonically in write order.
        let scan = crate::spool::read_events(&dir);
        let seq_of = |id: &str| scan.events.iter().find(|(n, _)| n == &format!("{id}.json")).unwrap().1["capture_seq"].as_u64().unwrap();
        assert!(seq_of("cne-x-ev") < seq_of("cnc-x-cp"), "evidence seq precedes dependent");
        // Delivery order is causal DESPITE the anti-causal filename order.
        let order: Vec<&str> = scan.events.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(order, vec!["cne-x-ev.json", "cnc-x-cp.json"], "evidence delivers before dependent: {order:?}");
        // Rewrite preserves the original seq — a flush state update is not
        // a new capture.
        let mut ev2 = ev.clone();
        ev2["state"] = serde_json::json!("accepted_by_service");
        crate::spool::write_event_atomic(&dir, "cne-x-ev", &ev2).unwrap();
        let scan2 = crate::spool::read_events(&dir);
        let seq_after = scan2.events.iter().find(|(n, _)| n == "cne-x-ev.json").unwrap().1["capture_seq"].as_u64().unwrap();
        assert_eq!(seq_after, seq_of("cne-x-ev"), "rewrite inherits original seq");
        // A third write gets a strictly higher seq.
        let l = serde_json::json!({"event_id": "cnl-x-l", "kind": "lesson", "payload": {"outcome": "x"}, "captured_at": "2026-01-01T00:00:00Z"});
        crate::spool::write_event_atomic(&dir, "cnl-x-l", &l).unwrap();
        let scan3 = crate::spool::read_events(&dir);
        let seq_l = scan3.events.iter().find(|(n, _)| n == "cnl-x-l.json").unwrap().1["capture_seq"].as_u64().unwrap();
        assert!(seq_l > seq_after, "seq strictly increases");
        let order3: Vec<&str> = scan3.events.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(order3, vec!["cne-x-ev.json", "cnc-x-cp.json", "cnl-x-l.json"], "full causal order: {order3:?}");
        let _ = std::fs::remove_dir_all(&dir);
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
