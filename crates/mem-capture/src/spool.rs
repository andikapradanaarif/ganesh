//! Durable local spool primitives: atomic event writes, ordered readback,
//! time and event-identity helpers. Crash-safety lives here and nowhere else.

use serde_json::Value;
use std::path::{Path, PathBuf};

pub(crate) fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    unix_to_rfc3339(secs)
}

/// Unix seconds → strict RFC3339 UTC — the exact shape the service's
/// occurred_at validation accepts. Shared by capture timestamps and the
/// git-commit hook, whose author dates arrive with non-UTC offsets.
pub(crate) fn unix_to_rfc3339(secs: u64) -> String {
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
pub(crate) fn now_rfc3339() -> String {
    now_iso()
}

/// Stable event identity: timestamp + pid + process-local sequence, unique
/// across captures on one installation and collision-free across machines.
pub(crate) fn fresh_event_id(kind: &str) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("evt-{kind}-{nanos}-{}-{}", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

pub(crate) fn events_dir(spool: &Path) -> PathBuf {
    spool.join("events")
}

/// Atomic durable write: temp file in the same directory, fsync, rename.
/// A crash anywhere in the sequence leaves either the old file or nothing —
/// never a torn record.
/// Event identifiers become spool file names: enforce the service's strict
/// alphabet before any path is built. `/`, `..` and friends are rejected
/// here rather than relying on the filesystem to fail safe.
pub(crate) fn valid_event_id(id: &str) -> bool {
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

#[cfg(unix)]
fn restrict_path(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))
}

/// Highest capture_seq currently in the spool, scanning event files.
/// O(N) per first-write: the honest price of cross-process monotonicity at
/// personal-spool scale. Concurrent writers can tie on the same seq — the
/// kind-weight tie-break in read_events keeps evidence before dependents
/// even then, and the multi-pass flush loop is the residual safety net.
fn scan_max_capture_seq(dir: &Path) -> Option<u64> {
    let mut max_seq = 0u64;
    let rd = std::fs::read_dir(dir).ok()?;
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(ent.path()) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if let Some(s) = v.get("capture_seq").and_then(Value::as_u64) {
                    max_seq = max_seq.max(s);
                }
            }
        }
    }
    Some(max_seq)
}

/// Kind weights for causal ordering: dependencies in this system flow only
/// downward — checkpoints and lessons carry supports citing evidence;
/// evidence never carries supports. Evidence must therefore deliver first.
fn kind_weight(kind: &str) -> u8 {
    match kind {
        "evidence" => 0,
        "checkpoint" => 1,
        "lesson" => 2,
        _ => 3,
    }
}

/// The spool holds private memory contents — checkpoints, lessons, commit
/// metadata — not just metadata about them. Keys at 0600 mean little if the
/// memory itself is world-readable through the default 0022 umask.
pub(crate) fn write_event_atomic(spool: &Path, event_id: &str, doc: &Value) -> Result<(), String> {
    if !valid_event_id(event_id) {
        return Err(format!("invalid event id {event_id:?}: must be [A-Za-z0-9._-], no '..', <= 200 chars"));
    }
    let dir = events_dir(spool);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create spool: {e}"))?;
    // Privacy is enforced fail-closed on the paths the spool itself manages —
    // the events directory and the event files. The caller-supplied PARENT
    // directory is never mutated: capture accepts arbitrary --spool paths,
    // and chmodding a pre-existing shared directory can break other users
    // of it. Contents stay protected because events/ at 0700 shields
    // everything beneath it.
    #[cfg(unix)]
    restrict_path(&dir, 0o700)?;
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
    // Explicit causal ordering: capture_seq is a monotonically increasing
    // write-order number assigned here, at the only point that knows the
    // spool's actual state. Timestamps cannot carry this invariant —
    // second-precision now_iso ties on every consolidation batch, and the
    // alphabetical filename tie-break is ANTI-causal (cnc- checkpoint sorts
    // before cne- evidence), so flush was delivering dependents before
    // their supports on every batch and relying on error classification to
    // survive the wrong order. Rewrites (flush state transitions) preserve
    // the original seq: a state update is not a new capture.
    let doc = if doc.get("capture_seq").is_some() {
        doc.clone()
    } else {
        let mut owned = doc.clone();
        let inherited = std::fs::read_to_string(&fin)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("capture_seq").and_then(Value::as_u64));
        let seq = match inherited {
            Some(s) => s,
            None => match scan_max_capture_seq(&dir).unwrap_or(0).checked_add(1) {
                Some(s) => s,
                // A u64::MAX capture_seq means a hand-edited or corrupt-but-
                // valid spool file — fail loudly rather than wrap to a
                // colliding sequence or panic debug builds.
                None => return Err("capture_seq space exhausted (u64::MAX present in spool) — inspect the spool for a hand-edited or corrupt sequence number before capturing further".to_string()),
            },
        };
        owned["capture_seq"] = serde_json::json!(seq);
        owned
    };
    let text = serde_json::to_string_pretty(&doc).map_err(|e| format!("encode: {e}"))?;
    std::fs::write(&tmp, &text).map_err(|e| format!("write tmp: {e}"))?;
    // fsync the file before rename, and propagate failure: a capture that
    // cannot survive a crash must not report itself durable.
    {
        let f = std::fs::File::open(&tmp).map_err(|e| format!("open tmp for sync: {e}"))?;
        f.sync_all().map_err(|e| format!("sync tmp: {e}"))?;
    }
    std::fs::rename(&tmp, &fin).map_err(|e| format!("rename: {e}"))?;
    #[cfg(unix)]
    restrict_path(&fin, 0o600)?;
    // fsync the parent directory so the rename itself is durable — file
    // content sync alone does not guarantee the directory entry survives.
    if let Ok(d) = std::fs::File::open(&dir) {
        d.sync_all().map_err(|e| format!("sync spool directory: {e}"))?;
    }
    Ok(())
}

/// A spool scan: the healthy events plus a LOUD accounting of every entry
/// that could not be read. Corruption is never silently dropped — a corrupt
/// event that vanishes from both flush and status is invisible memory loss,
/// and the spool is precisely the component meant to stay honest under
/// imperfect local conditions.
pub(crate) struct SpoolScan {
    pub events: Vec<(String, Value)>,
    pub corrupt: Vec<String>,
}

pub(crate) fn read_events(spool: &Path) -> SpoolScan {
    let dir = events_dir(spool);
    let mut out = Vec::new();
    let mut corrupt = Vec::new();
    match std::fs::read_dir(&dir) {
        Ok(rd) => {
            for ent in rd {
                match ent {
                    Err(e) => corrupt.push(format!("directory entry error in {}: {e}", dir.display())),
                    Ok(ent) => {
                        let name = ent.file_name().to_string_lossy().to_string();
                        if name.starts_with('.') || !name.ends_with(".json") {
                            continue;
                        }
                        match std::fs::read_to_string(ent.path()) {
                            Err(e) => corrupt.push(format!("{name}: unreadable: {e}")),
                            Ok(text) => match serde_json::from_str::<Value>(&text) {
                                Err(e) => corrupt.push(format!("{name}: malformed JSON: {e}")),
                                Ok(v) => out.push((name, v)),
                            },
                        }
                    }
                }
            }
        }
        Err(e) => {
            // A missing events directory is simply an empty spool; an
            // EXISTING but unreadable one is corruption-class.
            if dir.exists() {
                corrupt.push(format!("spool events directory {} is unreadable: {e}", dir.display()));
            }
        }
    }
    // Flush order is EXPLICIT causal write order, not timestamp inference:
    // capture_seq is assigned monotonically at write time, so an event is
    // always delivered after every event written before it — in particular
    // after the evidence its supports cite, because supports can only be
    // constructed for evidence already written (consolidation builds
    // evidence records before dependents, and manual capture cannot cite a
    // revision it has not seen). Events without capture_seq are defensive
    // cases (hand-edited or partially written entries): they cannot be
    // ordered against the seq chain, so they sort first with the
    // captured_at ordering among themselves. Ties (concurrent writers scanning the same
    // max) break by kind weight — evidence before checkpoints before
    // lessons, the direction dependencies actually flow — then captured_at,
    // then filename for determinism.
    out.sort_by(|a, b| {
        let sa = a.1.get("capture_seq").and_then(Value::as_u64);
        let sb = b.1.get("capture_seq").and_then(Value::as_u64);
        let primary = match (sa, sb) {
            (Some(x), Some(y)) => x.cmp(&y),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        };
        primary
            .then_with(|| {
                kind_weight(a.1.get("kind").and_then(Value::as_str).unwrap_or(""))
                    .cmp(&kind_weight(b.1.get("kind").and_then(Value::as_str).unwrap_or("")))
            })
            .then_with(|| {
                let ca = a.1.get("captured_at").and_then(Value::as_str).unwrap_or("");
                let cb = b.1.get("captured_at").and_then(Value::as_str).unwrap_or("");
                ca.cmp(cb)
            })
            .then_with(|| a.0.cmp(&b.0))
    });
    SpoolScan { events: out, corrupt }
}


