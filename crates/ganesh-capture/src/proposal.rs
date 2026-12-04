//! Proposal validation and batch construction for the write-time
//! consolidator. Everything here mirrors the server's hardened tier-2
//! contract exactly — local validation must never accept what the service
//! would reject, because accepted-locally/rejected-remotely is the exact
//! desynchronization the consolidator exists to prevent.

use crate::schema::json_type;
use crate::sha256::sha256_hex;
use crate::spool::{now_iso, valid_event_id};
use serde_json::{json, Value};

pub(crate) const FIELD_CAP: usize = 400;
pub(crate) const BODY_CAP: usize = 1200;
pub(crate) const VALID_STATUSES: [&str; 3] = ["observed", "proposed", "unverified"];
pub(crate) const VALID_CATEGORIES: [&str; 3] = ["task", "user", "environment"];

pub(crate) struct Record {
    pub(crate) kind: String,
    pub(crate) index: usize,
    pub(crate) event_id: String,
    pub(crate) doc: Value,
    pub(crate) rejection: Option<Vec<String>>,
}

fn validate_len(name: &str, v: &str, cap: usize, reasons: &mut Vec<String>) {
    if v.trim().is_empty() {
        reasons.push(format!("{name} must be non-empty"));
    }
    if v.len() > cap {
        reasons.push(format!("{name} {} bytes exceeds {cap}-byte cap", v.len()));
    }
}


fn current_unix() -> Option<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}

pub(crate) fn parse_date_unix(s: &str) -> Option<i64> {
    // Reject impossible calendar dates (e.g. 2026-02-31) before converting
    // so --since and occurred_at share the exact same calendar rules — without
    // this check Howard Hinnant's formula would silently wrap Feb 31 into March.
    if !valid_calendar_date(s) {
        return None;
    }
    let parts: Vec<i64> = s.split('-').filter_map(|p| p.parse().ok()).collect();
    if parts.len() != 3 {
        return None;
    }
    let (y, m, d) = (parts[0], parts[1], parts[2]);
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


pub(crate) fn build_batch(project: &str, input_digest: &str, proposal: &Value, allow_cross: bool, inputs: &str) -> Vec<Record> {
    let mut out = Vec::new();
    let ev_count = proposal["evidence"].as_array().map(|a| a.len()).unwrap_or(0);
    let mut ev_ids: Vec<String> = Vec::new();
    let mut ev_valid: Vec<bool> = Vec::new();
    let mut ev_scopes: Vec<String> = Vec::new();

    for (i, ev) in proposal["evidence"].as_array().cloned().unwrap_or_default().iter().enumerate() {
        let event_id = derive_id(project, input_digest, "evidence", i);
        ev_ids.push(event_id.clone());
        let mut reasons = Vec::new();
        check_string_fields(ev, &["title", "text", "scope", "occurred_at"], &mut reasons);
        let title = ev["title"].as_str().unwrap_or("").to_string();
        // Trim ONCE before both validation and payload construction — the
        // exact bytes stored must be the exact bytes verified as a source
        // span, or the verbatim invariant leaks at the edges.
        let text = ev["text"].as_str().unwrap_or("").trim().to_string();
        validate_len("title", &title, FIELD_CAP, &mut reasons);
        if text.is_empty() {
            reasons.push("text must be non-empty".into());
        } else if !inputs.contains(&text) {
            // THE tiering invariant: tier 1 is verbatim source revisions by
            // definition (roadmap §6). Processor-generated text that is not
            // an exact span of the input transcript is fabrication-capable —
            // an adversarial or confused processor could turn "the deploy
            // was postponed" into evidence saying "the deploy completed
            // successfully" and ground observed lessons on it. Verbatim
            // verification is the fail-closed contract: evidence either
            // quotes the source or it does not exist.
            reasons.push("evidence text must be a verbatim span of the input transcript — tier-1 evidence is verbatim source by definition, never processor paraphrase".into());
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
        ev_scopes.push(ev["scope"].as_str().unwrap_or("").to_string());
        out.push(Record { kind: "evidence".into(), index: i, event_id, doc, rejection: if reasons.is_empty() { None } else { Some(reasons) } });
    }

    for (kind, specs) in [("checkpoint", &proposal["checkpoints"]), ("lesson", &proposal["lessons"])] {
        for (i, r) in specs.as_array().cloned().unwrap_or_default().iter().enumerate() {
            let event_id = derive_id(project, input_digest, kind, i);
            let mut reasons = Vec::new();
            check_string_fields(r, &["verification_status", "objective", "completed_work", "last_verified_action", "blocker", "next_step", "category", "scope", "use_when", "check_locally", "what_was_tried", "outcome"], &mut reasons);
            // audience must be an array of strings when present.
            if let Some(aud) = r.get("audience") {
                match aud.as_array() {
                    Some(arr) => {
                        for a in arr {
                            if !a.is_string() {
                                reasons.push(format!("audience element {a} must be a string"));
                            }
                        }
                    }
                    None => reasons.push("audience must be an array of strings".into()),
                }
            }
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
            // Strict typing: malformed indices ("0", 0.5, negatives) are
            // processor confusion the operator must see — silently dropping
            // them rewrites a grounding attempt into an ungrounded record.
            let mut idxs: Vec<usize> = Vec::new();
            if let Some(raw_idxs) = r.get("supports_evidence_indices") {
                match raw_idxs.as_array() {
                    Some(arr) => {
                        for x in arr {
                            match x.as_u64() {
                                Some(v) => idxs.push(v as usize),
                                None => reasons.push(format!("supports_evidence_indices element {x} must be a non-negative integer")),
                            }
                        }
                    }
                    None => reasons.push("supports_evidence_indices must be an array of non-negative integers".into()),
                }
            }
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
                    continue;
                }
                if !ev_valid.get(*ix).copied().unwrap_or(false) {
                    // A dependent on locally-rejected evidence can never
                    // become usable: the support revision will never exist,
                    // so the service classifies the failure as ordering-
                    // transient grounding and flush retries it FOREVER.
                    // Rejecting here is the only honest outcome.
                    reasons.push(format!("supporting evidence index {ix} was itself rejected — dependent cannot ground"));
                    continue;
                }
                // Scope-eligibility mirror (write.rs validate_support_in_
                // scope): a dependent declaring scope S surfaces only where
                // its support is eligible, and eligibility requires the
                // support's scope empty or case-insensitively equal to S.
                // Missing this mirror is worse than an ordinary remote
                // rejection: the server 400 carries error_kind grounding —
                // the ordering-transient class — so flush retries a failure
                // no retry can ever resolve, forever, never dead-lettering.
                // Permanent limbo is the exact desynchronization this mirror
                // exists to prevent. (Only lessons carry scope in the
                // consolidation schema; checkpoints are scope-free.)
                let dep_scope = r["scope"].as_str().unwrap_or("");
                let sup_scope = ev_scopes.get(*ix).map(String::as_str).unwrap_or("");
                if !dep_scope.is_empty() && !sup_scope.is_empty() && !sup_scope.eq_ignore_ascii_case(dep_scope) {
                    reasons.push(format!(
                        "supporting evidence index {ix} has scope {sup_scope:?} incompatible with dependent scope {dep_scope:?} — the server requires support scope empty or equal (case-insensitive); use empty scope on evidence for universal citability"
                    ));
                }
            }
            let supports: Vec<String> = idxs.iter().filter(|ix| **ix < ev_count).map(|ix| evidence_revision(project, &ev_ids[*ix])).collect();
            let supplied = r.get("occurred_at");
            if kind == "checkpoint" && supplied.is_none() {
                // Checkpoints ARE handoff chronology: the brief orders them
                // newest-first by occurred_at, so a missing value means the
                // service stamps the eventual flush/acceptance time — and a
                // sleep-time pass over an older transcript then jumps ahead
                // of newer correct work purely because it ran later. In a
                // fail-closed pipeline correct chronology cannot depend on
                // prompt compliance, so the field is REQUIRED here: the
                // processor must derive it deterministically from the
                // transcript (byte-determinism makes that exactly as
                // idempotent as every other field) or decline to emit the
                // checkpoint when no trustworthy event time exists. Lessons
                // may be genuinely timeless, so their occurred_at stays
                // optional — but validated with the same mirror when present.
                reasons.push(
                    "occurred_at is required for checkpoints — derive it deterministically from the transcript (YYYY-MM-DD or RFC3339 UTC); if the transcript has no honest date, decline to emit the checkpoint rather than stamping consolidation time".into()
                );
            }
            if let Some(oa) = supplied {
                match oa.as_str() {
                    Some(v) => {
                        let v = v.trim();
                        if v.is_empty() {
                            reasons.push("occurred_at must be non-empty when present".into());
                        } else if !valid_occurred_at(v) {
                            reasons.push(format!("occurred_at must be RFC3339 UTC (YYYY-MM-DDTHH:MM:SSZ) or YYYY-MM-DD, got {v:?}"));
                        } else if let (Some(evt), Some(now)) = (occurred_unix(v), current_unix()) {
                            if evt > now + 86400 {
                                reasons.push(format!("occurred_at {v:?} is more than one day in the future"));
                            }
                        }
                    }
                    None => reasons.push(format!("occurred_at must be a string, got {}", json_type(oa))),
                }
            }
            let mut payload = json!({
                "project": project,
                "verification_status": vstatus,
                "supports": supports,
            });
            if let Some(v) = r.get("occurred_at").and_then(Value::as_str) {
                let v = v.trim();
                if !v.is_empty() {
                    payload["occurred_at"] = json!(v);
                }
            }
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



/// Nested type strictness: an LLM emitting {"completed_work": {"step": ...}}
/// is CONFUSED output the operator must see — silently treating it as absent
/// rewrites the record's meaning. Presence with the wrong type is a local
/// rejection; absence is fine only for optional fields.
fn check_string_fields(r: &Value, fields: &[&str], reasons: &mut Vec<String>) {
    for f in fields {
        if let Some(v) = r.get(f) {
            if !v.is_string() {
                reasons.push(format!("{f} must be a string, got {}", json_type(v)));
            }
        }
    }
}

pub(crate) fn evidence_revision(project: &str, event_id: &str) -> String {
    // Client-computable mirror of the server's composed_id — supports
    // reference the revision the evidence write will commit as.
    format!("ev-{}-{project}-{event_id}", project.len())
}
