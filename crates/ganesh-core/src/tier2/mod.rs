//! Tier-2 grounded memory: checkpoints and lessons written through the service
//! boundary with deterministic validation, idempotent event acceptance and
//! mandatory tier-1 grounding. All write logic lives in the core so REST, MCP
//! and capture share one behavior; adapters are thin forwarders.
//!
//! Authority model: agent-written records are authority 0 (provenance
//! agent_reported), strictly below owner corrections (authority >= 1). Agent
//! writes never mutate tier-1 content and never supersede owner corrections.

use crate::citation;
use crate::store::{Store, StoreError};
use crate::types::ManifestEntry;
use rusqlite::params;

pub mod write;
pub mod render;
#[cfg(test)]
mod tests;

pub use write::*;
pub use render::*;


#[derive(Debug)]
pub enum Tier2Error {
    /// 400 — deterministic validation failure (missing fields, oversize body,
    /// ungrounded write, malformed identifiers).
    Validation(String),
    /// 403/404 — the caller lacks mutation authority over the target project.
    Ownership(String),
    /// 409 — idempotency payload mismatch or forbidden supersession target.
    Conflict(String),
    /// 410 — the event was accepted once, but its revision no longer exists:
    /// retention deletion is terminal, never silent-replayable.
    Gone(String, String),
    /// 500 — store failure.
    Store(StoreError),
}


#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WriteReceipt {
    /// "accepted" | "already_accepted"
    pub status: String,
    pub event_id: String,
    pub revision: String,
    pub citation: String,
    /// Revision of the inline-evidence record committed inside the same
    /// transaction, when the write carried one (PR #229 review): receipt
    /// health must aggregate EVERY revision the composed write committed —
    /// the main revision embedding cleanly while its evidence row is
    /// dense-invisible is a degraded write, and narrowing the check to the
    /// receipt revision alone misreports it as healthy.
    #[serde(default)]
    pub evidence_revision: Option<String>,
}


#[derive(Debug, Clone, serde::Deserialize, Default)]
pub struct InlineEvidence {
    #[serde(default)]
    pub title: String,
    pub text: String,
    #[serde(default)]
    pub occurred_at: String,
    #[serde(default)]
    pub source_type: String,
}


#[derive(Debug, Clone, serde::Deserialize)]
pub struct EvidenceSpec {
    pub event_id: String,
    pub article_id: String,
    pub title: String,
    pub project: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub source_type: String,
    pub occurred_at: String,
    pub text: String,
    #[serde(default)]
    pub supersedes: Option<String>,
    #[serde(default)]
    pub supersede_mode: String,
    #[serde(default)]
    pub claim_key: String,
}


#[derive(Debug, Clone, serde::Deserialize)]
pub struct CheckpointSpec {
    pub event_id: String,
    pub project: String,
    #[serde(default)]
    pub scope: String,
    /// Event time of the checkpoint itself — RFC3339 UTC or YYYY-MM-DD.
    /// Omitted means the service clock at acceptance; offline captures set
    /// this at capture time so replayed chronology is honest.
    #[serde(default)]
    pub occurred_at: Option<String>,
    pub objective: String,
    #[serde(default)]
    pub completed_work: Option<String>,
    #[serde(default)]
    pub last_verified_action: Option<String>,
    #[serde(default)]
    pub blocker: Option<String>,
    #[serde(default)]
    pub next_step: Option<String>,
    #[serde(default)]
    pub workspace_rev: Option<String>,
    pub verification_status: String,
    #[serde(default)]
    pub supports: Vec<String>,
    #[serde(default)]
    pub supersedes: Option<String>,
    #[serde(default)]
    pub inline_evidence: Option<InlineEvidence>,
}


#[derive(Debug, Clone, serde::Deserialize)]
pub struct LessonSpec {
    pub event_id: String,
    /// Event time — RFC3339 UTC or YYYY-MM-DD; omitted means service clock.
    #[serde(default)]
    pub occurred_at: Option<String>,
    pub project: String,
    #[serde(default)]
    pub audience: Vec<String>,
    pub category: String,
    #[serde(default)]
    pub scope: String,
    pub use_when: String,
    pub check_locally: String,
    pub what_was_tried: String,
    pub outcome: String,
    pub verification_status: String,
    #[serde(default)]
    pub supports: Vec<String>,
    #[serde(default)]
    pub supersedes: Option<String>,
    #[serde(default)]
    pub claim_key: String,
    #[serde(default)]
    pub inline_evidence: Option<InlineEvidence>,
}


/// Hard anti-overfit body cap (FrontierMemory 1.0: bloated stubs fail to
/// generalize). Applies to the rendered lesson passage text.
pub const LESSON_BODY_CAP: usize = 1200;


/// Per-field byte cap for checkpoint/lesson typed fields — enforced at write
/// time so the compact-brief budget never depends on read-path truncation of
/// meaningful content.
pub const TIER2_FIELD_CAP: usize = 400;


pub const VALID_STATUSES: [&str; 3] = ["observed", "proposed", "unverified"];

pub const VALID_CATEGORIES: [&str; 3] = ["task", "user", "environment"];


/// Event identifiers become revision-id components and travel in URLs, spool
/// files and receipts: a restricted deterministic alphabet keeps every surface
/// well-formed. Capture clients generate `evt-<ts>-<seq>` shapes.
fn valid_event_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}


/// Canonical payload hash: sha256 over length-prefixed fields in caller-fixed
/// order. Length prefixing makes concatenation unambiguous regardless of field
/// content, and the caller fixes field order per endpoint so retries of the
/// same logical event hash identically.
fn hash_fields(fields: &[&str]) -> String {
    let mut buf = Vec::new();
    for f in fields {
        buf.extend_from_slice(&(f.len() as u64).to_le_bytes());
        buf.extend_from_slice(f.as_bytes());
    }
    citation::sha256_hex(&buf)
}


/// Canonical idempotency hash over the complete write payload. Arrays are
/// sorted before encoding so ordering differences cannot split or merge
/// identities, and the encoding is structured JSON — never ambiguous string
/// joining, so `["a,b","c"]` and `["a","b,c"]` hash distinctly. Inline
/// evidence is part of the payload in full: replaying an event id with a
/// modified evidence excerpt is a different write and must conflict.
fn canonical_hash(kind: &str, fields: serde_json::Value) -> String {
    let canonical = serde_json::json!({ "kind": kind, "fields": fields });
    let mut buf = serde_json::to_vec(&canonical).unwrap_or_default();
    buf.shrink_to_fit();
    citation::sha256_hex(&buf)
}


fn sorted_copy(xs: &[String]) -> Vec<String> {
    let mut v: Vec<String> = xs.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    v.sort();
    v.dedup();
    v
}


fn inline_evidence_json(ev: &Option<InlineEvidence>) -> serde_json::Value {
    match ev {
        Some(e) => serde_json::json!({
            "title": e.title, "text": e.text, "occurred_at": e.occurred_at, "source_type": e.source_type,
        }),
        None => serde_json::Value::Null,
    }
}


fn nonempty(v: &str) -> bool {
    !v.trim().is_empty()
}


/// Article-ID namespace enforcement. Source rows are shared by bare
/// article_id, so a write in one project attaching to another project's
/// article both leaks the first writer's source metadata into the second
/// project's citations and deadlocks retention deletion (source deletion
/// requires authority over EVERY revision of the source). Two rules close
/// it: the service-composed cp-/ls- namespaces are reserved for the tier-2
/// records they denote, and no write may attach to an article whose existing
/// revisions belong to a different project. Same-project article reuse
/// (several evidence pieces of one deploy log) stays legitimate.
/// Injective service-composed id: length-prefixing the project component
/// makes the composition unambiguous for ANY hyphenated strings — project
/// "service" + event "api-deploy" and project "service-api" + event
/// "deploy" can never collide, because the digit-run-plus-dash segmentation
/// is exact. Bare concatenation was silently lossy for such pairs: two
/// genuinely different writes composed one revision id and the second
/// permanently conflicted.
fn composed_id(kind: &str, project: &str, event_id: &str) -> String {
    format!("{kind}-{}-{project}-{event_id}", project.len())
}


fn validate_article_namespace_tx(conn: &rusqlite::Connection, article_id: &str, project: &str) -> Result<(), Tier2Error> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT project FROM revisions WHERE article_id = ?1"
    ).map_err(crate::store::StoreError::from).map_err(Tier2Error::Store)?;
    let projects: Vec<String> = stmt.query_map(params![article_id], |r| r.get::<_, String>(0))
        .map_err(crate::store::StoreError::from).map_err(Tier2Error::Store)?
        .flatten().collect();
    if projects.iter().any(|p| p != project) {
        return Err(Tier2Error::Validation(format!(
            "article_id {article_id:?} is not usable"
        )));
    }
    Ok(())
}


fn validate_article_namespace(store: &Store, article_id: &str, project: &str, reserved_ok: bool) -> Result<(), Tier2Error> {
    if !reserved_ok && (article_id.starts_with("cp-") || article_id.starts_with("ls-") || article_id.starts_with("inline-")) {
        return Err(Tier2Error::Validation(format!(
            "article_id {article_id:?} uses the service-composed cp-/ls-/inline- namespace reserved for tier-2 records"
        )));
    }
    validate_article_namespace_tx(&store.conn, article_id, project)
}


/// Days-from-civil conversion (Howard Hinnant's algorithm) so chronology
/// comparisons need no external crates.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}


fn parse_digits(s: &str, a: usize, b: usize) -> Option<i64> {
    s.as_bytes().get(a..b).and_then(|w| std::str::from_utf8(w).ok())?.parse().ok()
}


/// Parse a validated RFC3339-UTC or calendar-date chronology string into
/// unix seconds. Date-only values resolve to end-of-day UTC — generous for
/// the skew bound, never premature for rejection.
fn unix_from_chronology(s: &str) -> Option<i64> {
    let (y, mo, d) = (parse_digits(s, 0, 4)?, parse_digits(s, 5, 7)?, parse_digits(s, 8, 10)?);
    let days = days_from_civil(y, mo, d);
    if s.len() == 10 {
        return Some(days * 86400 + 86399);
    }
    let (h, mi, sec) = (parse_digits(s, 11, 13)?, parse_digits(s, 14, 16)?, parse_digits(s, 17, 19)?);
    Some(days * 86400 + h * 3600 + mi * 60 + sec)
}


fn current_unix() -> Option<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64)
}


/// Event-time resolution shared by checkpoints and lessons: a caller
/// supplied occurred_at must be valid chronology (RFC3339 UTC or calendar
/// date); omitted means the service clock at acceptance time. Offline
/// captures carry their capture timestamp forward so replayed events keep
/// their original position in the brief's chronology.
fn resolve_occurred_at(specific: &Option<String>) -> Result<String, Tier2Error> {
    match specific.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => {
            if !crate::types::valid_occurred_at(s) {
                return Err(Tier2Error::Validation(format!(
                    "occurred_at must be RFC3339 UTC (YYYY-MM-DDTHH:MM:SSZ) or YYYY-MM-DD, got {s:?}"
                )));
            }
            // Future-skew bound: event time may not sit more than one
            // calendar day ahead of the service clock (24h tolerance absorbs
            // clock skew across machines). Without the bound a writer could
            // pin a far-future timestamp to the top of every brief forever.
            if let (Some(evt), Some(now)) = (unix_from_chronology(s), current_unix()) {
                if evt > now + 86400 {
                    return Err(Tier2Error::Validation(format!(
                        "occurred_at {s:?} is more than one day in the future"
                    )));
                }
            }
            Ok(s.trim().to_string())
        }
        None => Ok(crate::types::now_rfc3339()),
    }
}


/// Idempotency check: same event + same payload → already accepted; same
/// event + different payload → conflict. Returns the stored revision on
/// replay so the receipt can echo it without a second write.
fn idempotency_check(store: &Store, project: &str, event_id: &str, payload_hash: &str) -> Result<Option<String>, Tier2Error> {
    // Fail closed: only a clean no-rows result means "never seen". Any other
    // SQLite error (locked db, corrupt row, io) propagates — treating it as
    // not-found would double-accept a retried event and silently fork the
    // idempotency ledger.
    let row: Option<(String, String)> = match store.conn.query_row(
        "SELECT payload_hash, revision FROM idempotency_events WHERE project = ?1 AND event_id = ?2",
        params![project, event_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    ) {
        Ok(r) => Some(r),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(e) => return Err(Tier2Error::Store(crate::store::StoreError::from(e))),
    };
    match row {
        None => Ok(None),
        Some((hash, revision)) if hash == payload_hash => {
            // A matching ledger entry means the service accepted this exact
            // write — but only if the revision still exists. After retention
            // deletion the correct answer is 410 Gone: never "already
            // accepted" (nothing is there) and never a silent re-accept
            // (purged data must not resurrect through replay).
            let alive: i64 = store.conn.query_row(
                "SELECT COUNT(*) FROM revisions WHERE revision = ?1",
                params![revision],
                |r| r.get(0),
            ).map_err(crate::store::StoreError::from).map_err(Tier2Error::Store)?;
            if alive == 0 {
                return Err(Tier2Error::Gone(event_id.to_string(), revision));
            }
            Ok(Some(revision))
        }
        Some(_) => Err(Tier2Error::Conflict(format!(
            "event {event_id} already accepted with different payload in project {project}"
        ))),
    }
}


fn record_idempotency(tx: &rusqlite::Connection, project: &str, event_id: &str, payload_hash: &str, revision: &str) -> Result<(), Tier2Error> {
    tx.execute(
        "INSERT INTO idempotency_events (project, event_id, payload_hash, revision, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![project, event_id, payload_hash, revision, crate::types::now_iso()],
    )?;
    Ok(())
}


/// The citation token of a revision's first passage — the durable receipt
/// handle. Passage ids are deterministic, so the token is reproducible.
fn first_citation(revision: &str) -> String {
    citation::token_for(&format!("{revision}#p1"))
}


#[allow(clippy::too_many_arguments)]
fn base_entry(
    article_id: &str,
    title: &str,
    revision: &str,
    bytes: &[u8],
    project: &str,
    scope: &str,
    source_type: &str,
    occurred_at: &str,
    author: &str,
) -> ManifestEntry {
    ManifestEntry {
        article_id: article_id.to_string(),
        title: title.to_string(),
        pageid: 0,
        revision: revision.to_string(),
        revision_url: String::new(),
        publisher: String::new(),
        url: String::new(),
        license: String::new(),
        license_url: String::new(),
        permission: String::new(),
        retrieved: String::new(),
        bytes: bytes.len() as u64,
        sha256: citation::sha256_hex(bytes),
        file: String::new(),
        family: String::new(),
        effective_from: None,
        effective_until: None,
        occurred_at: Some(occurred_at.to_string()),
        author: author.to_string(),
        source_type: source_type.to_string(),
        project: project.to_string(),
        scope: scope.to_string(),
        authority: 0,
        supersedes: None,
        supersede_mode: String::new(),
        claim_key: String::new(),
        audience: String::new(),
        supports: vec![],
    }
}


/// Import-boundary validation for service-composed entries, mirroring the
/// checks import_snapshot performs: lifecycle dates and revision-id reuse.
/// Digest/bytes are internally consistent by construction (composed here).
fn validate_importable(store: &Store, entry: &ManifestEntry, bytes: &[u8]) -> Result<(), Tier2Error> {
    if crate::store::project_name_invalid(&entry.project) {
        return Err(Tier2Error::Validation(format!(
            "invalid project name {:?}: commas are not allowed",
            entry.project
        )));
    }
    if crate::store::revision_id_invalid(&entry.revision) {
        return Err(Tier2Error::Validation(format!(
            "invalid revision id {:?}: `#` and ASCII control characters are not allowed",
            entry.revision
        )));
    }
    for (field, value) in [
        ("effective_from", entry.effective_from.as_deref()),
        ("effective_until", entry.effective_until.as_deref()),
    ] {
        if let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) {
            if !crate::types::valid_calendar_date(v) {
                return Err(Tier2Error::Validation(format!("invalid lifecycle date {field}={v}")));
            }
        }
    }
    let exists: bool = store
        .conn
        .query_row("SELECT 1 FROM revisions WHERE revision = ?1", params![entry.revision], |_| Ok(()))
        .is_ok();
    if exists {
        return Err(Tier2Error::Conflict(format!(
            "revision {} already exists — event replay should have been caught by idempotency",
            entry.revision
        )));
    }
    let tombstoned: bool = store
        .conn
        .query_row("SELECT 1 FROM revision_tombstones WHERE revision = ?1", params![entry.revision], |_| Ok(()))
        .is_ok();
    if tombstoned {
        // Service-derived ids are event-scoped; a tombstoned one means the
        // event was accepted, then deleted under retention. Exact reimport is
        // the late-arrival path — but for composed writes the idempotency
        // layer already answers replays, so reaching here is always a fresh
        // write colliding with a purged one. Fail closed.
        return Err(Tier2Error::Conflict(format!(
            "revision {} was previously accepted and deleted; use a new event_id",
            entry.revision
        )));
    }
    validate_article_namespace(store, &entry.article_id, &entry.project, true)?;
    let _ = bytes;
    Ok(())
}


fn valid_status(s: &str) -> bool {
    VALID_STATUSES.contains(&s)
}


impl std::fmt::Display for Tier2Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Tier2Error::Validation(m) => write!(f, "validation: {m}"),
            Tier2Error::Ownership(m) => write!(f, "ownership: {m}"),
            Tier2Error::Conflict(m) => write!(f, "conflict: {m}"),
            Tier2Error::Gone(e, r) => write!(f, "event {e} was deleted by retention (revision {r} no longer exists)"),
            Tier2Error::Store(e) => write!(f, "store: {e}"),
        }
    }
}


impl From<rusqlite::Error> for Tier2Error {
    fn from(e: rusqlite::Error) -> Self {
        Tier2Error::Store(StoreError::from(e))
    }
}


impl From<StoreError> for Tier2Error {
    fn from(e: StoreError) -> Self {
        Tier2Error::Store(e)
    }
}
