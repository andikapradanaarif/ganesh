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
/// O(N) per write: the honest price of cross-process monotonicity at
/// personal-spool scale. Concurrent writers can no longer tie on the same
/// seq — the spool lock serializes every allocation — and the scan only
/// seeds the durable allocator so pre-existing spools never regress.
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

/// In-process serializer for spool mutations. The OS file lock alone cannot
/// order threads inside one process on every platform, and the in-process
/// mutex alone cannot order independent processes sharing one spool — both
/// layers are required, acquired in this exact order everywhere.
static SPOOL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// RAII guard holding BOTH the in-process mutex and the cross-process OS
/// file lock on <spool>/events/.spool.lock. Every spool mutation — capture
/// writes, sequence allocation, flush state transitions — must run under
/// this guard so a concurrent capture, consolidate, or flush in another
/// process (or thread) can never interleave inside the
/// check → compare → sequence → write → fsync → rename → fsync-dir
/// transaction. Before this lock existed, two processes writing the same
/// event id could both pass the absence check and rename over each other,
/// silently acking a payload that is not the one on disk.
pub(crate) struct SpoolGuard {
    file: std::fs::File,
    _inproc: std::sync::MutexGuard<'static, ()>,
}

impl Drop for SpoolGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Acquire the spool mutation lock for `dir` (the events directory, which
/// must already exist). Blocking is the correct semantic: captures queue
/// behind each other rather than failing spuriously — a capture is never
/// in a hurry compared to the cost of losing memory.
pub(crate) fn lock_spool(dir: &Path) -> Result<SpoolGuard, String> {
    let inproc = SPOOL_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let lock_path = dir.join(".spool.lock");
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // The lock file is created before any chmod can apply — create it
        // 0600 from the start even though it carries no contents, both for
        // hygiene and to model the pattern the event temp files depend on.
        opts.mode(0o600);
    }
    let file = opts.open(&lock_path).map_err(|e| format!("open spool lock {}: {e}", lock_path.display()))?;
    file.lock().map_err(|e| format!("acquire spool lock {}: {e}", lock_path.display()))?;
    Ok(SpoolGuard { file, _inproc: inproc })
}

/// Allocate the next capture_seq under the held spool lock. The sequence
/// is durable: the last allocated value lives in <spool>/events/.capture_seq
/// (atomically updated like every other spool write), and allocation seeds
/// from max(stored, scan of existing events) so a pre-existing spool —
/// including one written before the durable allocator existed — never
/// regresses or collides. Fails loudly on u64 exhaustion rather than
/// wrapping into collisions.
fn allocate_capture_seq(dir: &Path) -> Result<u64, String> {
    let seq_path = dir.join(".capture_seq");
    let stored = match std::fs::read_to_string(&seq_path) {
        Ok(text) => match text.trim().parse::<u64>() {
            Ok(v) => v,
            Err(e) => return Err(format!("spool sequence file {} is corrupt ({e}) — refusing to allocate a possibly-colliding capture_seq; inspect the spool before capturing further", seq_path.display())),
        },
        // Cold spool (no counter file yet): seed from a scan of existing
        // events so pre-feature spools never regress or collide. Steady
        // state — the counter file exists — trusts it alone: every
        // allocation is persisted before use, so the stored value can never
        // lag the events on disk, and skipping the directory scan keeps
        // sequence allocation O(1) in spool size.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => scan_max_capture_seq(dir).unwrap_or(0),
        Err(e) => return Err(format!("read spool sequence file {}: {e}", seq_path.display())),
    };
    let base = stored;
    let next = match base.checked_add(1) {
        Some(s) => s,
        // A u64::MAX capture_seq means a hand-edited or corrupt-but-valid
        // spool file — fail loudly rather than wrap to a colliding sequence
        // or panic debug builds.
        None => return Err("capture_seq space exhausted (u64::MAX present in spool) — inspect the spool for a hand-edited or corrupt sequence number before capturing further".to_string()),
    };
    // Persist BEFORE use: a crash after the rename but before this write
    // would otherwise re-issue the same seq to the next capture. Atomicity
    // is the same unique-temp + fsync + rename + dir-sync pattern as event
    // writes.
    write_small_atomic(&seq_path, next.to_string().as_bytes())?;
    Ok(next)
}

/// Write small internal spool metadata bytes atomically: unique temp file,
/// fsync, rename, fsync the directory. Used for the capture_seq counter —
/// event writes carry their own transaction in write_event_atomic.
fn write_small_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = path.parent().ok_or_else(|| format!("no parent for {}", path.display()))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("meta");
    let tmp = dir.join(format!(".{name}.{}.{}.tmp", std::process::id(), TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let write_result = (|| -> Result<(), String> {
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(|e| format!("create tmp {}: {e}", tmp.display()))?;
        f.write_all(bytes).map_err(|e| format!("write tmp {}: {e}", tmp.display()))?;
        f.sync_all().map_err(|e| format!("sync tmp {}: {e}", tmp.display()))?;
        drop(f);
        std::fs::rename(&tmp, path).map_err(|e| format!("rename tmp {}: {e}", tmp.display()))?;
        if let Ok(d) = std::fs::File::open(dir) {
            d.sync_all().map_err(|e| format!("sync spool directory: {e}"))?;
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_result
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
    let fin = dir.join(format!("{event_id}.json"));
    let text = serde_json::to_string_pretty(doc).map_err(|e| format!("encode: {e}"))?;
    // The entire mutation transaction — existence check, payload comparison,
    // sequence allocation, temp write, fsync, rename, directory fsync —
    // runs under the spool lock. Without it, two processes (or a capture
    // racing a flush state transition) could both pass the absence check
    // and rename over each other: the loser's payload silently vanished
    // while BOTH callers reported a durable capture of their own bytes.
    let _guard = lock_spool(&dir)?;
    // Idempotency keys on the canonical PAYLOAD bytes — the same identity
    // the service dedupes by. The doc envelope legitimately mutates across
    // flush state transitions (captured_locally → accepted_by_service plus
    // the returned revision), so envelope comparison would reject the
    // flush's own bookkeeping. Same event id with a DIFFERENT payload is a
    // conflict — never a silent overwrite, because overwriting would rewrite
    // history the service may already have accepted under the original
    // payload.
    //
    // Read semantics are fail-closed, three-way: genuinely absent is the
    // only case treated as a fresh capture. An UNREADABLE file (permission
    // or IO error) aborts the write instead of being mistaken for absence —
    // and an existing file that is not valid UTF-8 + valid JSON is
    // corruption the write must never pave over: the bytes are exactly what
    // an operator has left to diagnose, so the error preserves them
    // untouched on disk.
    let existing: Option<String> = match std::fs::read(&fin) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("existing spool entry {} unreadable ({e}) — refusing to overwrite; inspect or remove it manually", fin.display())),
        Ok(bytes) => match String::from_utf8(bytes) {
            Err(_) => return Err(format!("existing spool entry {} is not valid UTF-8 — refusing to overwrite corrupt local history; inspect or remove it manually", fin.display())),
            Ok(text) => {
                if serde_json::from_str::<Value>(&text).is_err() {
                    return Err(format!("existing spool entry {} is malformed JSON — refusing to overwrite corrupt local history; inspect or remove it manually", fin.display()));
                }
                Some(text)
            }
        },
    };
    if let Some(existing) = existing.as_deref() {
        let payload_of = |text: &str| -> String {
            serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|v| v.get("payload").cloned())
                .map(|p| serde_json::to_string(&p).unwrap_or_default())
                .unwrap_or_else(|| text.to_string())
        };
        if payload_of(existing) == payload_of(&text) {
            // Same event payload — but a fresh capture must never regress
            // the envelope: an event the service already accepted (or
            // dead-lettered) stays in that terminal state with its receipt,
            // or flush delivery progress would silently rewind to
            // captured_locally on every hook retry. Only the flush path
            // itself may rewrite terminal/accepted envelopes, and it always
            // preserves or advances state — so detect a state regression and
            // make the rewrite a no-op.
            if let Ok(ev) = serde_json::from_str::<Value>(existing) {
                if let Ok(nv) = serde_json::from_str::<Value>(&text) {
                    let terminal = |s: Option<&str>| matches!(s, Some("accepted_by_service") | Some("rejected_deleted") | Some("rejected_invalid") | Some("rejected_conflict"));
                    let old_s = ev["state"].as_str();
                    let new_s = nv["state"].as_str();
                    // Terminal states are immutable receipts: once the
                    // service has accepted or dead-lettered an event, NO
                    // same-payload rewrite may alter that outcome — in
                    // particular two racing flush processes can classify the
                    // same delivery differently (one accepted, one rejected),
                    // and the loser must never overwrite the winner's
                    // terminal receipt. First terminal writer wins.
                    let regressing = terminal(old_s)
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
    // write-order number allocated here, under the spool lock, from a durable
    // on-disk counter seeded by the spool scan — concurrent processes can
    // never tie or regress, including on pre-existing spools. Timestamps
    // cannot carry this invariant — second-precision now_iso ties on every
    // consolidation batch, and the alphabetical filename tie-break is
    // ANTI-causal (cnc- checkpoint sorts before cne- evidence), so flush
    // was delivering dependents before their supports on every batch and
    // relying on error classification to survive the wrong order. Rewrites
    // (flush state transitions) preserve the original seq: a state update
    // is not a new capture.
    let doc = if doc.get("capture_seq").is_some() {
        doc.clone()
    } else {
        let mut owned = doc.clone();
        let inherited = existing
            .as_deref()
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
            .and_then(|v| v.get("capture_seq").and_then(Value::as_u64));
        let seq = match inherited {
            Some(s) => s,
            None => allocate_capture_seq(&dir)?,
        };
        owned["capture_seq"] = serde_json::json!(seq);
        owned
    };
    let text = serde_json::to_string_pretty(&doc).map_err(|e| format!("encode: {e}"))?;
    // Unique temp file per writer — never a shared fixed name. The old
    // fixed .{id}.tmp let two concurrent writers truncate each other's
    // in-flight bytes mid-fsync. create_new makes a collision with another
    // live writer impossible (pid+counter are unique within and across
    // processes), and 0600 means memory contents are never even transiently
    // world-readable through a permissive umask.
    use std::io::Write;
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = dir.join(format!(".{event_id}.{}.{}.tmp", std::process::id(), TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let write_result = (|| -> Result<(), String> {
        let mut opts = std::fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).map_err(|e| format!("create tmp: {e}"))?;
        // fsync the file before rename, and propagate failure: a capture
        // that cannot survive a crash must not report itself durable.
        f.write_all(text.as_bytes()).map_err(|e| format!("write tmp: {e}"))?;
        f.sync_all().map_err(|e| format!("sync tmp: {e}"))?;
        drop(f);
        std::fs::rename(&tmp, &fin).map_err(|e| format!("rename: {e}"))?;
        #[cfg(unix)]
        restrict_path(&fin, 0o600)?;
        // fsync the parent directory so the rename itself is durable — file
        // content sync alone does not guarantee the directory entry survives.
        if let Ok(d) = std::fs::File::open(&dir) {
            d.sync_all().map_err(|e| format!("sync spool directory: {e}"))?;
        }
        Ok(())
    })();
    if write_result.is_err() {
        // Never strand a temp file on failure — a dot-prefixed leftover is
        // invisible to read_events, so it would leak silently otherwise.
        let _ = std::fs::remove_file(&tmp);
    }
    write_result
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


#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "mem-capture-spool-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ))
    }

    fn event_doc(state: &str, payload: &str) -> Value {
        json!({
            "kind": "checkpoint",
            "state": state,
            "captured_at": "2025-01-01T00:00:00Z",
            "payload": { "text": payload }
        })
    }

    #[test]
    fn terminal_acceptance_is_immutable_under_same_payload_rewrite() {
        // F1 hardening: once an event carries a terminal receipt, no
        // same-payload rewrite may alter it — two racing flush processes can
        // classify the same delivery differently, and the loser must never
        // overwrite the winner's accepted_by_service receipt with a
        // rejection (or vice versa). First terminal writer wins.
        let dir = test_dir("term");
        let spool = dir.as_path();
        let mut accepted = event_doc("accepted_by_service", "the remembered fact");
        accepted["revision"] = json!("rev-1");
        write_event_atomic(spool, "evt-term", &accepted).unwrap();
        let before = std::fs::read(spool.join("events").join("evt-term.json")).unwrap();

        // A racing flush that classified the delivery as a rejection must be
        // a no-op — Ok(()) without touching the file.
        let rejected = event_doc("rejected_invalid", "the remembered fact");
        write_event_atomic(spool, "evt-term", &rejected).unwrap();
        let after = std::fs::read(spool.join("events").join("evt-term.json")).unwrap();
        assert_eq!(before, after, "terminal receipt must survive a same-payload rejection rewrite byte-identically");
        let persisted: Value = serde_json::from_slice(&after).unwrap();
        assert_eq!(persisted["state"].as_str(), Some("accepted_by_service"));
        assert_eq!(persisted["revision"].as_str(), Some("rev-1"));
        let _ = std::fs::remove_dir_all(&dir);

        // Dead-lettered terminal states are equally immutable.
        let dir2 = test_dir("term2");
        let rejected_first = event_doc("rejected_conflict", "the remembered fact");
        write_event_atomic(dir2.as_path(), "evt-term2", &rejected_first).unwrap();
        let before2 = std::fs::read(dir2.join("events").join("evt-term2.json")).unwrap();
        write_event_atomic(dir2.as_path(), "evt-term2", &accepted).unwrap();
        assert_eq!(before2, std::fs::read(dir2.join("events").join("evt-term2.json")).unwrap(), "rejected terminal state must not be overwritten by a late acceptance either");
        let _ = std::fs::remove_dir_all(&dir2);

        // Control: the normal flush transition from captured_locally still
        // rewrites — otherwise delivery progress would never persist.
        let dir3 = test_dir("live");
        write_event_atomic(dir3.as_path(), "evt-live", &event_doc("captured_locally", "the remembered fact")).unwrap();
        write_event_atomic(dir3.as_path(), "evt-live", &accepted).unwrap();
        let live: Value = serde_json::from_slice(&std::fs::read(dir3.join("events").join("evt-live.json")).unwrap()).unwrap();
        assert_eq!(live["state"].as_str(), Some("accepted_by_service"), "captured_locally must still advance to terminal states");
        let _ = std::fs::remove_dir_all(&dir3);
    }
}
