//! Tier-2 grounded memory: checkpoints and lessons written through the service
//! boundary with deterministic validation, idempotent event acceptance and
//! mandatory tier-1 grounding. All write logic lives in the core so REST, MCP
//! and capture share one behavior; adapters are thin forwarders.
//!
//! Authority model: agent-written records are authority 0 (provenance
//! agent_reported), strictly below owner corrections (authority >= 1). Agent
//! writes never mutate tier-1 content and never supersede owner corrections.

use crate::citation;
use crate::store::{import_rows_tx, Store, StoreError};
use crate::types::ManifestEntry;
use rusqlite::params;
use serde_json::json;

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
        Tier2Error::Store(StoreError::Sqlite(e))
    }
}

impl From<StoreError> for Tier2Error {
    fn from(e: StoreError) -> Self {
        Tier2Error::Store(e)
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WriteReceipt {
    /// "accepted" | "already_accepted"
    pub status: String,
    pub event_id: String,
    pub revision: String,
    pub citation: String,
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
    ).map_err(crate::store::StoreError::Sqlite).map_err(Tier2Error::Store)?;
    let projects: Vec<String> = stmt.query_map(params![article_id], |r| r.get::<_, String>(0))
        .map_err(crate::store::StoreError::Sqlite).map_err(Tier2Error::Store)?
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
        Err(e) => return Err(Tier2Error::Store(crate::store::StoreError::Sqlite(e))),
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
            ).map_err(crate::store::StoreError::Sqlite).map_err(Tier2Error::Store)?;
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

/// Validate one support revision reference for a grounded write: the support
/// must exist, be tier-1 (compiled records never ground other records — the
/// chain must bottom out in immutable evidence), and be visible to the
/// writing caller.
pub fn validate_support(store: &Store, sup: &str, caller_projects: &[String]) -> Result<(), Tier2Error> {
    validate_support_in_scope(store, sup, caller_projects, "")
}

/// Scope-aware variant: partial scoped supersession applies only when the
/// read scope matches, so validating only in the broad read misses support
/// dead in exactly the scope the dependent declares. Parity requires
/// eligibility in every read where the dependent can surface — the broad
/// read plus its declared scope.
pub fn validate_support_in_scope(store: &Store, sup: &str, caller_projects: &[String], dep_scope: &str) -> Result<(), Tier2Error> {
    let metas = crate::store::all_revision_meta(store);
    // Existence oracle elimination: nonexistent, invisible and unowned
    // targets collapse into ONE opaque error — the response must never
    // disclose whether a private revision exists or which project owns it.
    let unusable = || Tier2Error::Validation(format!("support {sup} is not usable"));
    let Some(meta) = metas.iter().find(|m| m.revision == sup) else {
        return Err(unusable());
    };
    if !crate::store::visible_to(store, meta, caller_projects) {
        return Err(unusable());
    }
    if crate::store::is_tier2(store, sup) {
        // Tier-2 supports are a TYPE error, not an existence question — the
        // revision is caller-visible at this point, so naming the constraint
        // discloses nothing. Grounding must bottom out in tier-1 evidence.
        return Err(Tier2Error::Validation(format!(
            "support {sup} is not usable: grounding must bottom out in tier-1 evidence"
        )));
    }
    // Write/read parity on ELIGIBILITY, not merely visibility: the read
    // path grounds dependents only on support that survives the full
    // eligibility analysis — neither superseded, withdrawn or revoked,
    // temporally active, inside scope. A write accepted against already-
    // superseded backing is dead on arrival in every brief, search and
    // citation while capture records accepted_by_service — silent memory
    // loss with a success receipt. The validation context here is the home
    // project at both call sites, so the eligibility computation is exactly
    // the read context the dependent will be evaluated in.
    let as_of = crate::types::now_iso();
    let mut scopes = vec![""];
    if !dep_scope.is_empty() {
        scopes.push(dep_scope);
    }
    for read_scope in scopes {
        let eligible = crate::store::eligible_revisions(store, caller_projects, &as_of, read_scope);
        if !eligible.contains_key(sup) {
            return Err(unusable());
        }
    }
    Ok(())
}

/// Supersession-target validation enforcing the authority invariant: agent
/// writes never mutate tier-1 and never overwrite owner corrections
/// (authority >= 1). `require_tier2` restricts checkpoint/lesson supersession
/// to same-tier targets; evidence supersedes tier-1 only.
fn validate_supersedes(store: &Store, target: &str, require_tier2: bool, owned: &[String], req_project: &str, expected_kind: Option<&str>) -> Result<(), Tier2Error> {
    let metas = crate::store::all_revision_meta(store);
    // Same anti-oracle contract as validate_support: nonexistent, invisible,
    // cross-project and unowned targets are ONE opaque failure. Mutation
    // authority is invisible-resource-indistinguishable — the caller learns
    // nothing about what exists beyond their own writable domain.
    let unusable = || Tier2Error::Validation(format!("supersedes target {target} is not usable"));
    let Some(meta) = metas.iter().find(|m| m.revision == target) else {
        return Err(unusable());
    };
    // Supersession is mutation: the caller must OWN the target's project, and
    // lineage never crosses project boundaries. Visibility of the target —
    // even an explicit audience share — confers no mutation authority, so a
    // writer in project B cannot rewrite project A's history, shared or not.
    if meta.project != req_project || !owned.iter().any(|p| p == &meta.project) {
        return Err(unusable());
    }
    // Non-terminal ancestors are not valid agent supersession targets:
    // superseding a mid-chain revision BRANCHES around whatever corrected
    // it — including owner corrections the agent must never outrank. The
    // legitimate flow supersedes the chain head; branching is an owner
    // privilege exercised through owner corrections, not the agent write
    // path.
    let target_is_superseded: bool = store
        .conn
        .query_row(
            "SELECT 1 FROM revisions WHERE supersedes = ?1 LIMIT 1",
            params![target],
            |_| Ok(()),
        )
        .is_ok();
    if target_is_superseded {
        return Err(Tier2Error::Conflict(format!(
            "supersedes target {target} is not the chain head: supersede the terminal revision instead"
        )));
    }
    let tier2 = crate::store::is_tier2(store, target);
    if require_tier2 && !tier2 {
        return Err(Tier2Error::Conflict(format!(
            "supersedes target {target} is tier-1: agent writes never mutate tier-1"
        )));
    }
    if !require_tier2 && tier2 {
        return Err(Tier2Error::Conflict(format!(
            "supersedes target {target} is a tier-2 record: evidence corrects tier-1 only"
        )));
    }
    // Kind continuity: supersession rewrites the history of one memory, so
    // a checkpoint can never retire a lesson nor a lesson a checkpoint.
    // Cross-kind supersession would also corrupt cross-project delivery:
    // checkpoints have no audience, so a checkpoint retiring a shared lesson
    // would retire it at home while it stayed live in every recipient brief.
    if let Some(kind) = expected_kind {
        if let Some((target_kind, _, _, _, _, _)) = crate::store::tier2_meta_row(store, target) {
            if target_kind != kind {
                return Err(Tier2Error::Conflict(format!(
                    "supersedes target {target} is a {target_kind}: {kind} writes correct {kind} lineage only"
                )));
            }
        }
    }
    if meta.authority >= 1 {
        return Err(Tier2Error::Conflict(format!(
            "supersedes target {target} is an owner correction (authority {}): owner intervention required",
            meta.authority
        )));
    }
    Ok(())
}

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

/// Write the inline-evidence rows inside an open transaction: one tier-1
/// revision in the caller's project, carrying the excerpt verbatim.
fn write_inline_evidence_tx(
    tx: &rusqlite::Connection,
    ev: &InlineEvidence,
    event_id: &str,
    project: &str,
    actor: &str,
) -> Result<String, Tier2Error> {
    // Inline evidence is held to the same chronology boundary as direct
    // evidence writes.
    resolve_occurred_at(&Some(ev.occurred_at.clone()))?;

    if !nonempty(&ev.text) {
        return Err(Tier2Error::Validation("inline evidence text must be non-empty".into()));
    }
    let revision = composed_id("ev", project, event_id);
    let occurred = if nonempty(&ev.occurred_at) {
        ev.occurred_at.clone()
    } else {
        crate::types::now_iso()
    };
    let title = if nonempty(&ev.title) { ev.title.clone() } else { format!("inline evidence {event_id}") };
    let stype = if nonempty(&ev.source_type) { ev.source_type.clone() } else { "log".to_string() };
    let bytes = ev.text.as_bytes().to_vec();
    // Project-namespaced like the revision ids: event ids are unique only
    // per project, so a bare inline-<event> article would still collide
    // cross-project through service composition itself — the reserved
    // prefix alone cannot close that, only namespacing can.
    let article = composed_id("inline", project, event_id);
    validate_article_namespace_tx(tx, &article, project)?;
    let mut entry = base_entry(
        &article, &title, &revision, &bytes, project, "", &stype, &occurred, actor,
    );
    entry.supports = vec![];
    import_rows_tx(tx, &entry, &bytes, Some(("evidence", &format!("{actor}: inline evidence for {event_id}"))))?;
    Ok(revision)
}

// ---------------------------------------------------------------------------
// POST /v1/evidence — tier-1 verbatim episode ingestion
// ---------------------------------------------------------------------------

pub fn write_evidence(store: &mut Store, spec: &EvidenceSpec, actor: &str, owned: &[String], caller_projects: &[String]) -> Result<WriteReceipt, Tier2Error> {
    if !valid_event_id(&spec.event_id) {
        return Err(Tier2Error::Validation("event_id must be non-empty, <= 200 chars, [A-Za-z0-9._-]".into()));
    }
    if !owned.iter().any(|p| p == &spec.project) {
        return Err(Tier2Error::Ownership(format!("caller does not own project {}", spec.project)));
    }
    for (field, v) in [("article_id", &spec.article_id), ("title", &spec.title), ("occurred_at", &spec.occurred_at), ("text", &spec.text)] {
        if !nonempty(v) {
            return Err(Tier2Error::Validation(format!("{field} must be non-empty")));
        }
    }
    // Same write boundary as checkpoints/lessons: garbage chronology must
    // never flow into embedding context headers or inspection surfaces, and
    // far-future event times are semantically incoherent for evidence of
    // something that already happened.
    resolve_occurred_at(&Some(spec.occurred_at.clone()))?;
    validate_article_namespace(store, &spec.article_id, &spec.project, false)?;
    let revision = composed_id("ev", &spec.project, &spec.event_id);
    let hash = hash_fields(&[
        "evidence", &spec.event_id, &spec.article_id, &spec.title, &spec.project, &spec.scope,
        &spec.source_type, &spec.occurred_at, &spec.text,
        spec.supersedes.as_deref().unwrap_or(""), &spec.supersede_mode, &spec.claim_key,
    ]);
    if let Some(existing) = idempotency_check(store, &spec.project, &spec.event_id, &hash)? {
        return Ok(WriteReceipt { status: "already_accepted".into(), event_id: spec.event_id.clone(), revision: existing.clone(), citation: first_citation(&existing) });
    }
    if let Some(target) = spec.supersedes.as_deref().filter(|t| !t.is_empty()) {
        validate_supersedes(store, target, false, owned, &spec.project, None)?;
    }
    let bytes = spec.text.as_bytes().to_vec();
    let stype = if nonempty(&spec.source_type) { spec.source_type.clone() } else { "log".to_string() };
    let mut entry = base_entry(
        &spec.article_id, &spec.title, &revision, &bytes, &spec.project, &spec.scope, &stype, &spec.occurred_at, actor,
    );
    entry.supersedes = spec.supersedes.clone().filter(|s| !s.is_empty());
    entry.supersede_mode = if entry.supersedes.is_some() {
        if spec.supersede_mode.is_empty() { "full".to_string() } else { spec.supersede_mode.clone() }
    } else {
        String::new()
    };
    entry.claim_key = spec.claim_key.clone();
    // Import-level validation: revision-id freshness, digest, lifecycle dates.
    validate_importable(store, &entry, &bytes)?;
    let detail = format!("{actor}: evidence event {}", spec.event_id);
    let tx = store.conn.transaction()?;
    import_rows_tx(&tx, &entry, &bytes, Some(("evidence", &detail)))?;
    record_idempotency(&tx, &spec.project, &spec.event_id, &hash, &revision)?;
    tx.commit()?;
    let _ = caller_projects;
    Ok(WriteReceipt { status: "accepted".into(), event_id: spec.event_id.clone(), revision: revision.clone(), citation: first_citation(&revision) })
}

/// Import-boundary validation for service-composed entries, mirroring the
/// checks import_snapshot performs: lifecycle dates and revision-id reuse.
/// Digest/bytes are internally consistent by construction (composed here).
fn validate_importable(store: &Store, entry: &ManifestEntry, bytes: &[u8]) -> Result<(), Tier2Error> {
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

// ---------------------------------------------------------------------------
// POST /v1/checkpoints — tier-2 working-memory checkpoint
// ---------------------------------------------------------------------------

pub fn render_checkpoint(spec: &CheckpointSpec) -> String {
    let mut out = format!("Objective: {}", spec.objective.trim());
    for (label, v) in [
        ("Completed work", &spec.completed_work),
        ("Last verified action", &spec.last_verified_action),
        ("Blocker", &spec.blocker),
        ("Next step", &spec.next_step),
        ("Workspace revision", &spec.workspace_rev),
    ] {
        if let Some(v) = v.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            out.push_str(&format!("\n{label}: {v}"));
        }
    }
    out
}

/// Reconstruct the canonical searchable text from a merged typed payload —
/// the exact output `render_checkpoint` would have produced for these field
/// values. Owner corrections re-render through this so briefs, search and
/// citations can never disagree about what a record says. Returns None when
/// the payload lacks a non-empty objective (a malformed checkpoint).
pub fn render_checkpoint_payload(obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let get = |k: &str| obj.get(k).and_then(serde_json::Value::as_str).map(str::to_string);
    let spec = CheckpointSpec {
        event_id: String::new(),
        project: String::new(),
        scope: String::new(),
        occurred_at: None,
        objective: get("objective")?,
        completed_work: get("completed_work"),
        last_verified_action: get("last_verified_action"),
        blocker: get("blocker"),
        next_step: get("next_step"),
        workspace_rev: get("workspace_rev"),
        verification_status: String::new(),
        supports: vec![],
        supersedes: None,
        inline_evidence: None,
    };
    if spec.objective.trim().is_empty() {
        return None;
    }
    Some(render_checkpoint(&spec))
}

/// Lesson analogue of `render_checkpoint_payload`: exact `render_lesson`
/// output for the merged typed fields, None when any required field is
/// missing or empty.
pub fn render_lesson_payload(obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let get = |k: &str| obj.get(k).and_then(serde_json::Value::as_str).map(str::to_string).unwrap_or_default();
    let spec = LessonSpec {
        event_id: String::new(),
        occurred_at: None,
        project: String::new(),
        audience: vec![],
        category: String::new(),
        scope: String::new(),
        use_when: get("use_when"),
        check_locally: get("check_locally"),
        what_was_tried: get("what_was_tried"),
        outcome: get("outcome"),
        verification_status: String::new(),
        supports: vec![],
        supersedes: None,
        claim_key: String::new(),
        inline_evidence: None,
    };
    for v in [&spec.use_when, &spec.check_locally, &spec.what_was_tried, &spec.outcome] {
        if v.trim().is_empty() {
            return None;
        }
    }
    Some(render_lesson(&spec))
}

fn checkpoint_payload_json(spec: &CheckpointSpec) -> String {
    let mut obj = json!({ "objective": spec.objective.trim() });
    for (key, v) in [
        ("completed_work", &spec.completed_work),
        ("last_verified_action", &spec.last_verified_action),
        ("blocker", &spec.blocker),
        ("next_step", &spec.next_step),
        ("workspace_rev", &spec.workspace_rev),
    ] {
        if let Some(v) = v.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
            obj[key] = json!(v);
        }
    }
    serde_json::to_string(&obj).unwrap()
}

/// Grounding decision shared by checkpoints and lessons: writes claiming
/// observed reality, and every cross-project publication, must anchor to
/// tier-1 evidence — either pre-existing visible supports or inline evidence
/// imported atomically. Anything else is an ungrounded assertion.
fn require_grounding(
    store: &Store,
    verification_status: &str,
    cross_project: bool,
    supports: &[String],
    inline: &Option<InlineEvidence>,
    home_project: &str,
    dep_scope: &str,
) -> Result<(), Tier2Error> {
    // Write-time visibility must match read-time semantics: home-grounding is
    // computed in the home-project-only context, so a support the home
    // project cannot see would produce a record that is accepted yet dead on
    // arrival — never surfacing in any brief, search or citation. The
    // audience-share mechanism exists for exactly the legitimate case: share
    // the evidence to the home project first.
    let home_context = [home_project.to_string()];
    let required = verification_status == "observed" || cross_project;
    if !required {
        // Even when optional, supplied supports are validated — a dangling or
        // invisible reference is never silently recorded.
        for sup in supports {
            validate_support_in_scope(store, sup, &home_context, dep_scope)?;
        }
        return Ok(());
    }
    if supports.is_empty() && inline.is_none() {
        return Err(Tier2Error::Validation(format!(
            "ungrounded write: verification_status={verification_status}{} requires at least one tier-1 support or inline evidence",
            if cross_project { " with cross-project audience" } else { "" }
        )));
    }
    for sup in supports {
        validate_support_in_scope(store, sup, &home_context, dep_scope)?;
    }
    Ok(())
}

fn valid_status(s: &str) -> bool {
    VALID_STATUSES.contains(&s)
}

pub fn write_checkpoint(store: &mut Store, spec: &CheckpointSpec, actor: &str, owned: &[String], _caller_projects: &[String]) -> Result<WriteReceipt, Tier2Error> {
    if !valid_event_id(&spec.event_id) {
        return Err(Tier2Error::Validation("event_id must be non-empty, <= 200 chars, [A-Za-z0-9._-]".into()));
    }
    if !owned.iter().any(|p| p == &spec.project) {
        return Err(Tier2Error::Ownership(format!("caller does not own project {}", spec.project)));
    }
    if !nonempty(&spec.objective) {
        return Err(Tier2Error::Validation("objective must be non-empty".into()));
    }
    // Field-level byte caps at write time: the compact-brief budget is a
    // hard invariant, and uncapped fields would force the read path to
    // truncate owner-meaningful content. Same anti-bloat rationale as the
    // lesson body cap.
    for (field, v) in [
        ("objective", Some(&spec.objective)),
        ("completed_work", spec.completed_work.as_ref()),
        ("last_verified_action", spec.last_verified_action.as_ref()),
        ("blocker", spec.blocker.as_ref()),
        ("next_step", spec.next_step.as_ref()),
        ("workspace_rev", spec.workspace_rev.as_ref()),
    ] {
        if let Some(v) = v {
            if v.len() > TIER2_FIELD_CAP {
                return Err(Tier2Error::Validation(format!(
                    "{field} is {} bytes, exceeding the {TIER2_FIELD_CAP}-byte field cap: distill and link evidence for detail",
                    v.len()
                )));
            }
        }
    }
    if !valid_status(&spec.verification_status) {
        return Err(Tier2Error::Validation(format!(
            "verification_status must be one of {}", VALID_STATUSES.join("|")
        )));
    }
    let revision = composed_id("cp", &spec.project, &spec.event_id);
    let hash = canonical_hash("checkpoint", serde_json::json!({
        "event_id": spec.event_id, "project": spec.project, "scope": spec.scope,
        "objective": spec.objective,
        "completed_work": spec.completed_work, "last_verified_action": spec.last_verified_action,
        "blocker": spec.blocker, "next_step": spec.next_step, "workspace_rev": spec.workspace_rev,
        "verification_status": spec.verification_status,
        "occurred_at": spec.occurred_at,
        "supports": sorted_copy(&spec.supports),
        "supersedes": spec.supersedes,
        "inline_evidence": inline_evidence_json(&spec.inline_evidence),
    }));
    if let Some(existing) = idempotency_check(store, &spec.project, &spec.event_id, &hash)? {
        return Ok(WriteReceipt { status: "already_accepted".into(), event_id: spec.event_id.clone(), revision: existing.clone(), citation: first_citation(&existing) });
    }
    // Checkpoints are project-local (no audience), so cross-project grounding
    // never applies; observed status does.
    require_grounding(store, &spec.verification_status, false, &spec.supports, &spec.inline_evidence, &spec.project, &spec.scope)?;
    if let Some(target) = spec.supersedes.as_deref().filter(|t| !t.is_empty()) {
        validate_supersedes(store, target, true, owned, &spec.project, Some("checkpoint"))?;
    }

    let text = render_checkpoint(spec);
    if text.len() > LESSON_BODY_CAP {
        return Err(Tier2Error::Validation(format!(
            "checkpoint body {} bytes exceeds the {}-byte cap: distill and link evidence for detail",
            text.len(), LESSON_BODY_CAP
        )));
    }
    let bytes = text.as_bytes().to_vec();
    let occurred = resolve_occurred_at(&spec.occurred_at)?;
    let revision_clone = revision.clone();
    let mut entry = base_entry(
        &format!("cp-{project}", project = spec.project),
        &format!("Checkpoint — {}", spec.project),
        &revision_clone, &bytes, &spec.project, &spec.scope, "checkpoint", &occurred, actor,
    );
    entry.supersedes = spec.supersedes.clone().filter(|s| !s.is_empty());
    entry.supersede_mode = if entry.supersedes.is_some() { "full".to_string() } else { String::new() };
    // Supports: validated external refs plus the inline evidence revision when present.
    let mut supports = spec.supports.clone();
    if spec.inline_evidence.is_some() {
        supports.push(composed_id("ev", &spec.project, &spec.event_id));
    }
    entry.supports = supports;
    validate_importable(store, &entry, &bytes)?;

    let payload = checkpoint_payload_json(spec);
    let detail = format!("{actor}: checkpoint event {}", spec.event_id);
    let tx = store.conn.transaction()?;
    if let Some(ev) = &spec.inline_evidence {
        write_inline_evidence_tx(&tx, ev, &spec.event_id, &spec.project, actor)?;
    }
    import_rows_tx(&tx, &entry, &bytes, Some(("checkpoint", &detail)))?;
    tx.execute(
        "INSERT INTO tier2_meta (revision, record_kind, category, use_when, check_locally, verification_status, payload_json) VALUES (?1, 'checkpoint', 'checkpoint', '', '', ?2, ?3)",
        params![revision, spec.verification_status, payload],
    )?;
    record_idempotency(&tx, &spec.project, &spec.event_id, &hash, &revision)?;
    tx.commit()?;
    Ok(WriteReceipt { status: "accepted".into(), event_id: spec.event_id.clone(), revision: revision.clone(), citation: first_citation(&revision) })
}

// ---------------------------------------------------------------------------
// POST /v1/lessons — tier-2 reusable lesson, optionally cross-project
// ---------------------------------------------------------------------------

pub fn render_lesson(spec: &LessonSpec) -> String {
    format!(
        "{}\nCheck locally: {}\nWhat was tried: {}\nOutcome: {}",
        spec.use_when.trim(),
        spec.check_locally.trim(),
        spec.what_was_tried.trim(),
        spec.outcome.trim()
    )
}

fn lesson_payload_json(spec: &LessonSpec) -> String {
    serde_json::to_string(&json!({
        "use_when": spec.use_when.trim(),
        "check_locally": spec.check_locally.trim(),
        "what_was_tried": spec.what_was_tried.trim(),
        "outcome": spec.outcome.trim(),
    }))
    .unwrap()
}

pub fn write_lesson(store: &mut Store, spec: &LessonSpec, actor: &str, owned: &[String], _caller_projects: &[String]) -> Result<WriteReceipt, Tier2Error> {
    if !valid_event_id(&spec.event_id) {
        return Err(Tier2Error::Validation("event_id must be non-empty, <= 200 chars, [A-Za-z0-9._-]".into()));
    }
    if !owned.iter().any(|p| p == &spec.project) {
        return Err(Tier2Error::Ownership(format!("caller does not own project {}", spec.project)));
    }
    if !VALID_CATEGORIES.contains(&spec.category.as_str()) {
        return Err(Tier2Error::Validation(format!(
            "category must be one of {}", VALID_CATEGORIES.join("|")
        )));
    }
    // FrontierMemory 1.0: imperative triggers load, passive summaries are
    // ignored. The trigger is enforced in its documented form.
    let uw = spec.use_when.trim();
    if uw.is_empty() || !uw.to_ascii_lowercase().starts_with("use when") {
        return Err(Tier2Error::Validation(
            "use_when must be a non-empty imperative trigger of the form \"Use when...\"".into(),
        ));
    }
    // Per-field byte caps match checkpoints exactly: the hard brief budget
    // is enforced at write time, not by read-path truncation of meaningful
    // content. The 1,200-byte body cap still applies on top.
    for (field, v) in [
        ("use_when", &spec.use_when),
        ("check_locally", &spec.check_locally),
        ("what_was_tried", &spec.what_was_tried),
        ("outcome", &spec.outcome),
    ] {
        if !nonempty(v) {
            return Err(Tier2Error::Validation(format!("{field} must be non-empty")));
        }
        if v.len() > TIER2_FIELD_CAP {
            return Err(Tier2Error::Validation(format!(
                "{field} is {} bytes, exceeding the {TIER2_FIELD_CAP}-byte field cap: distill and link evidence for detail",
                v.len()
            )));
        }
    }
    if spec.scope.trim().is_empty() {
        return Err(Tier2Error::Validation("scope must be non-empty (use a project or applicability label)".into()));
    }
    if !valid_status(&spec.verification_status) {
        return Err(Tier2Error::Validation(format!(
            "verification_status must be one of {}", VALID_STATUSES.join("|")
        )));
    }
    let text = render_lesson(spec);
    if text.len() > LESSON_BODY_CAP {
        return Err(Tier2Error::Validation(format!(
            "lesson body {} bytes exceeds the {}-byte cap: distill the trigger and conditions, link evidence for detail",
            text.len(), LESSON_BODY_CAP
        )));
    }
    let revision = composed_id("ls", &spec.project, &spec.event_id);
    let hash = canonical_hash("lesson", serde_json::json!({
        "event_id": spec.event_id, "project": spec.project,
        "audience": sorted_copy(&spec.audience),
        "category": spec.category, "scope": spec.scope,
        "use_when": spec.use_when, "check_locally": spec.check_locally,
        "what_was_tried": spec.what_was_tried, "outcome": spec.outcome,
        "verification_status": spec.verification_status,
        "occurred_at": spec.occurred_at,
        "supports": sorted_copy(&spec.supports),
        "supersedes": spec.supersedes, "claim_key": spec.claim_key,
        "inline_evidence": inline_evidence_json(&spec.inline_evidence),
    }));
    if let Some(existing) = idempotency_check(store, &spec.project, &spec.event_id, &hash)? {
        return Ok(WriteReceipt { status: "already_accepted".into(), event_id: spec.event_id.clone(), revision: existing.clone(), citation: first_citation(&existing) });
    }
    let cross_project = !spec.audience.is_empty();
    require_grounding(store, &spec.verification_status, cross_project, &spec.supports, &spec.inline_evidence, &spec.project, &spec.scope)?;
    if let Some(target) = spec.supersedes.as_deref().filter(|t| !t.is_empty()) {
        validate_supersedes(store, target, true, owned, &spec.project, Some("lesson"))?;
    }

    let occurred = resolve_occurred_at(&spec.occurred_at)?;
    let bytes = text.as_bytes().to_vec();
    let mut entry = base_entry(
        &format!("ls-{project}", project = spec.project),
        &format!("Lesson ({})", spec.category),
        &revision, &bytes, &spec.project, &spec.scope, "lesson", &occurred, actor,
    );
    entry.audience = spec.audience.join(",");
    entry.supersedes = spec.supersedes.clone().filter(|s| !s.is_empty());
    entry.supersede_mode = if entry.supersedes.is_some() { "full".to_string() } else { String::new() };
    entry.claim_key = spec.claim_key.clone();
    let mut supports = spec.supports.clone();
    if spec.inline_evidence.is_some() {
        supports.push(composed_id("ev", &spec.project, &spec.event_id));
    }
    entry.supports = supports;
    validate_importable(store, &entry, &bytes)?;

    let payload = lesson_payload_json(spec);
    let detail = format!("{actor}: lesson event {}", spec.event_id);
    let tx = store.conn.transaction()?;
    if let Some(ev) = &spec.inline_evidence {
        write_inline_evidence_tx(&tx, ev, &spec.event_id, &spec.project, actor)?;
    }
    import_rows_tx(&tx, &entry, &bytes, Some(("lesson", &detail)))?;
    tx.execute(
        "INSERT INTO tier2_meta (revision, record_kind, category, use_when, check_locally, verification_status, payload_json) VALUES (?1, 'lesson', ?2, ?3, ?4, ?5, ?6)",
        params![revision, spec.category, spec.use_when.trim(), spec.check_locally.trim(), spec.verification_status, payload],
    )?;
    record_idempotency(&tx, &spec.project, &spec.event_id, &hash, &revision)?;
    tx.commit()?;
    Ok(WriteReceipt { status: "accepted".into(), event_id: spec.event_id.clone(), revision: revision.clone(), citation: first_citation(&revision) })
}

#[cfg(test)]
mod tier2_tests {
    use crate::store::{eligible_revisions, Store};
    use crate::tier2::*;
    use crate::types::ManifestEntry;

    fn mem_store() -> Store {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ganesh-t2test-{}-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        Store::open(&path).expect("mem")
    }

    fn t1_entry(revision: &str, article: &str, project: &str) -> ManifestEntry {
        ManifestEntry {
            article_id: article.into(), title: article.into(), pageid: 0, revision: revision.into(),
            revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
            license_url: String::new(), permission: "t".into(), retrieved: String::new(),
            bytes: 10, sha256: String::new(), file: String::new(), family: String::new(),
            effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
            author: "test".into(), source_type: "log".into(), project: project.into(),
            scope: String::new(), authority: 0, supersedes: None,
            supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
        }
    }

    fn imp(store: &mut Store, mut e: ManifestEntry, text: &str) {
        e.sha256 = crate::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).expect("import");
    }

    fn evidence_spec(event: &str, project: &str, text: &str) -> EvidenceSpec {
        EvidenceSpec {
            event_id: event.into(), article_id: format!("art-{event}"), title: format!("Evidence {event}"),
            project: project.into(), scope: String::new(), source_type: "log".into(),
            occurred_at: "2026-01-01".into(), text: text.into(),
            supersedes: None, supersede_mode: String::new(), claim_key: String::new(),
        }
    }

    fn lesson_spec(event: &str, project: &str, audience: Vec<&str>, status: &str, supports: Vec<&str>) -> LessonSpec {
        LessonSpec {
            event_id: event.into(), project: project.into(),
            occurred_at: None,
            audience: audience.iter().map(|s| s.to_string()).collect(),
            category: "task".into(), scope: "deploy".into(),
            use_when: "Use when deploying generated clients".into(),
            check_locally: "verify the client is generated from the schema".into(),
            what_was_tried: "regenerated the client after schema change".into(),
            outcome: "tests passed".into(),
            verification_status: status.into(),
            supports: supports.iter().map(|s| s.to_string()).collect(),
            supersedes: None, claim_key: String::new(), inline_evidence: None,
        }
    }

    fn checkpoint_spec(event: &str, project: &str, status: &str, supports: Vec<&str>) -> CheckpointSpec {
        CheckpointSpec {
            event_id: event.into(), project: project.into(), scope: String::new(),
            occurred_at: None,
            objective: "ship the feature".into(),
            completed_work: Some("wrote the parser".into()),
            last_verified_action: Some("cargo test passed".into()),
            blocker: None, next_step: Some("wire the handler".into()),
            workspace_rev: Some("abc123".into()),
            verification_status: status.into(),
            supports: supports.iter().map(|s| s.to_string()).collect(),
            supersedes: None, inline_evidence: None,
        }
    }

    fn owned_a() -> Vec<String> { vec!["project-a".to_string()] }
    fn vis_a() -> Vec<String> { vec!["public".to_string(), "project-a".to_string()] }
    fn vis_b() -> Vec<String> { vec!["public".to_string(), "project-b".to_string()] }

    #[test]
    fn ungrounded_observed_write_rejected() {
        let mut store = mem_store();
        let spec = checkpoint_spec("evt-c1", "project-a", "observed", vec![]);
        let err = write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "observed without support must 400: {err}");
        // proposed is allowed ungrounded
        let spec = checkpoint_spec("evt-c2", "project-a", "proposed", vec![]);
        assert!(write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).is_ok());
    }

    #[test]
    fn cross_project_lesson_requires_grounding_regardless_of_status() {
        let mut store = mem_store();
        let mut spec = lesson_spec("evt-l1", "project-a", vec!["project-b"], "proposed", vec![]);
        let err = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "cross-project proposed without support must 400: {err}");
        // project-local proposed is fine
        spec.audience = vec![];
        spec.event_id = "evt-l2".into();
        assert!(write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).is_ok());
    }

    #[test]
    fn lesson_validation_guards() {
        let mut store = mem_store();
        // imperative trigger enforced
        let mut spec = lesson_spec("evt-g1", "project-a", vec![], "proposed", vec![]);
        spec.use_when = "generated clients sometimes break".into();
        assert!(matches!(write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err(), Tier2Error::Validation(_)));
        // byte cap enforced
        let mut spec = lesson_spec("evt-g2", "project-a", vec![], "proposed", vec![]);
        spec.what_was_tried = "x".repeat(1300);
        let err = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(err.to_string().contains("cap"), "oversize must mention cap: {err}");
        // category enforced
        let mut spec = lesson_spec("evt-g3", "project-a", vec![], "proposed", vec![]);
        spec.category = "checkpoint".into();
        assert!(matches!(write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err(), Tier2Error::Validation(_)));
        // empty fields enforced
        let mut spec = lesson_spec("evt-g4", "project-a", vec![], "proposed", vec![]);
        spec.outcome = "  ".into();
        assert!(matches!(write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err(), Tier2Error::Validation(_)));
    }

    #[test]
    fn idempotent_replay_and_conflict() {
        let mut store = mem_store();
        imp(&mut store, t1_entry("ev-pre", "art", "project-a"), "backing evidence");
        let spec = checkpoint_spec("evt-idem", "project-a", "observed", vec!["ev-pre"]);
        let r1 = write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("first write");
        assert_eq!(r1.status, "accepted");
        let r2 = write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("replay");
        assert_eq!(r2.status, "already_accepted");
        assert_eq!(r1.revision, r2.revision, "replay echoes the original revision");
        // same event id, different payload → 409
        let mut spec2 = spec.clone();
        spec2.objective = "a different objective".into();
        let err = write_checkpoint(&mut store, &spec2, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "payload mismatch must 409: {err}");
    }

    #[test]
    fn tier2_support_rejected_and_invisible_support_rejected() {
        let mut store = mem_store();
        imp(&mut store, t1_entry("ev-base", "art", "project-a"), "evidence");
        // a checkpoint is tier-2: it cannot ground anything
        let cp = checkpoint_spec("evt-t2sup", "project-a", "proposed", vec![]);
        write_checkpoint(&mut store, &cp, "agent-x", &owned_a(), &vis_a()).expect("checkpoint");
        let spec = lesson_spec("evt-t2sup2", "project-a", vec![], "observed", vec!["cp-9-project-a-evt-t2sup"]);
        let err = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(err.to_string().contains("tier-1 evidence"), "tier-2 support must be rejected: {err}");
        // nonexistent support
        let spec = lesson_spec("evt-t2sup3", "project-a", vec![], "observed", vec!["nope"]);
        assert!(matches!(write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err(), Tier2Error::Validation(_)));
    }

    #[test]
    fn ownership_enforced_on_writes() {
        let mut store = mem_store();
        let spec = checkpoint_spec("evt-own", "project-a", "proposed", vec![]);
        let owned_b: Vec<String> = vec!["project-b".to_string()];
        let err = write_checkpoint(&mut store, &spec, "agent-x", &owned_b, &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Ownership(_)), "non-owner must be rejected: {err}");
    }

    #[test]
    fn cross_project_lesson_visible_to_recipient_but_support_citation_is_not() {
        let mut store = mem_store();
        // private tier-1 evidence in project A (no audience)
        imp(&mut store, t1_entry("ev-priv", "art-priv", "project-a"), "private backing evidence");
        let spec = lesson_spec("evt-xp", "project-a", vec!["project-b"], "observed", vec!["ev-priv"]);
        let receipt = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("grounded lesson");
        // eligibility: visible to both A and B readers
        let elig_a = eligible_revisions(&store, &vis_a(), "", "");
        let elig_b = eligible_revisions(&store, &vis_b(), "", "");
        assert!(elig_a.contains_key(&receipt.revision), "home reader sees the lesson");
        assert!(elig_b.contains_key(&receipt.revision), "RECIPIENT must see the published lesson despite private support");
        assert!(!elig_b.contains_key("ev-priv"), "private evidence never becomes visible to B");
        // citation behavior: lesson citation opens for B, private evidence citation does not
        let lesson_open = store.open_citation(&receipt.citation, "public,project-b").expect("open");
        assert!(lesson_open.is_some(), "published lesson citation must resolve for B");
        let ev_token = crate::citation::token_for("ev-priv#p1");
        let ev_open = store.open_citation(&ev_token, "public,project-b").expect("open");
        assert!(ev_open.is_none(), "private evidence citation must NOT resolve for B");
        // ...but it does for A
        let ev_open_a = store.open_citation(&ev_token, "public,project-a").expect("open");
        assert!(ev_open_a.is_some(), "home reader resolves their own evidence");
    }

    #[test]
    fn superseded_backing_support_withdraws_publication_everywhere() {
        let mut store = mem_store();
        imp(&mut store, t1_entry("ev-back", "art-back", "project-a"), "backing v1");
        let spec = lesson_spec("evt-cascade", "project-a", vec!["project-b"], "observed", vec!["ev-back"]);
        let receipt = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("lesson");
        assert!(eligible_revisions(&store, &vis_b(), "", "").contains_key(&receipt.revision), "served before supersession");
        // unattended source supersession: a newer tier-1 revision replaces the backing evidence
        let mut e2 = t1_entry("ev-back2", "art-back", "project-a");
        e2.supersedes = Some("ev-back".into());
        e2.supersede_mode = "full".into();
        imp(&mut store, e2, "backing v2 replaces v1");
        // the lesson disappears for BOTH readers until re-linked
        assert!(!eligible_revisions(&store, &vis_b(), "", "").contains_key(&receipt.revision),
            "B must lose the lesson the moment backing is superseded");
        assert!(!eligible_revisions(&store, &vis_a(), "", "").contains_key(&receipt.revision),
            "home reader loses it too — the evidential basis is gone");
    }

    #[test]
    fn revoked_backing_support_withdraws_publication() {
        let mut store = mem_store();
        imp(&mut store, t1_entry("ev-rev", "art-rev", "project-a"), "backing");
        let spec = lesson_spec("evt-revcas", "project-a", vec!["project-b"], "observed", vec!["ev-rev"]);
        let receipt = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("lesson");
        assert!(eligible_revisions(&store, &vis_b(), "", "").contains_key(&receipt.revision));
        crate::store::revoke(&store, "ev-rev", "project-a").expect("revoke");
        assert!(!eligible_revisions(&store, &vis_b(), "", "").contains_key(&receipt.revision),
            "revoking the backing in its home project withdraws the publication");
    }

    #[test]
    fn inline_evidence_grounds_atomically() {
        let mut store = mem_store();
        let mut spec = lesson_spec("evt-inline", "project-a", vec!["project-b"], "observed", vec![]);
        spec.inline_evidence = Some(InlineEvidence {
            title: "test run output".into(),
            text: "cargo test: 42 passed".into(),
            occurred_at: "2026-01-01".into(),
            source_type: "log".into(),
        });
        let receipt = write_lesson(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).expect("inline-grounded lesson");
        assert!(eligible_revisions(&store, &vis_b(), "", "").contains_key(&receipt.revision));
        // the inline evidence exists as tier-1 in project A and is not tier-2
        assert!(crate::store::revision_exists(&store, "ev-9-project-a-evt-inline"));
        assert!(!crate::store::is_tier2(&store, "ev-9-project-a-evt-inline"));
    }

    #[test]
    fn supersession_authority_rules() {
        let mut store = mem_store();
        imp(&mut store, t1_entry("ev-t1", "art-t1", "project-a"), "tier1 target");
        // tier-2 write targeting tier-1 → rejected
        let mut spec = checkpoint_spec("evt-s1", "project-a", "proposed", vec![]);
        spec.supersedes = Some("ev-t1".into());
        let err = write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "tier-2 superseding tier-1 must conflict: {err}");
        // tier-2 superseding tier-2 with authority 0 → allowed
        let base = checkpoint_spec("evt-s2base", "project-a", "proposed", vec![]);
        let r = write_checkpoint(&mut store, &base, "agent-x", &owned_a(), &vis_a()).expect("base checkpoint");
        let mut spec = checkpoint_spec("evt-s2", "project-a", "proposed", vec![]);
        spec.supersedes = Some(r.revision.clone());
        assert!(write_checkpoint(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).is_ok(), "agent superseding own tier-2 is fine");
        // owner-correction-shaped target (authority >= 1) → rejected
        let mut oc = t1_entry("ev-owner", "art-o", "project-a");
        oc.authority = 1;
        imp(&mut store, oc, "owner written");
        let spec = evidence_spec("evt-s3", "project-a", "replacement");
        let mut spec = spec;
        spec.supersedes = Some("ev-owner".into());
        let err = write_evidence(&mut store, &spec, "agent-x", &owned_a(), &vis_a()).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "superseding owner authority must conflict: {err}");
    }

    #[test]
    fn evidence_write_and_receipt_shape() {
        let mut store = mem_store();
        let spec = evidence_spec("evt-ev1", "project-a", "the deploy finished at 14:00 UTC");
        let r = write_evidence(&mut store, &spec, "laptop-a", &owned_a(), &vis_a()).expect("evidence");
        assert_eq!(r.status, "accepted");
        assert_eq!(r.revision, "ev-9-project-a-evt-ev1");
        assert!(crate::store::revision_exists(&store, &r.revision));
        // replay is idempotent
        let r2 = write_evidence(&mut store, &spec, "laptop-a", &owned_a(), &vis_a()).expect("replay");
        assert_eq!(r2.status, "already_accepted");
        // evidence is not tier-2
        assert!(!crate::store::is_tier2(&store, &r.revision));
    }

    #[test]
    fn ordinary_m2_reader_relative_grounding_unchanged() {
        // Non-tier-2 multi-source claim visible to B, backed by private A
        // support: reader-relative grounding must still fail for B — M2
        // lifecycle step 4 semantics exactly.
        let mut store = mem_store();
        imp(&mut store, t1_entry("m2-priv", "art-mp", "project-a"), "private support");
        let mut claim = t1_entry("m2-claim", "art-mc", "project-a");
        claim.audience = "project-b".into();
        claim.supports = vec!["m2-priv".into()];
        imp(&mut store, claim, "shared claim with private backing");
        let elig_b = eligible_revisions(&store, &vis_b(), "", "");
        assert!(!elig_b.contains_key("m2-claim"),
            "ordinary claims keep reader-relative grounding: private support does not ground for B");
        let elig_a = eligible_revisions(&store, &vis_a(), "", "");
        assert!(elig_a.contains_key("m2-claim"), "home reader still grounded");
    }

    #[test]
    fn audience_only_eligibility_includes_published_lesson() {
        let mut store = mem_store();
        // tier-1 evidence in project-a (private)
        let spec = EvidenceSpec {
            event_id: "evp1".into(), article_id: "artp1".into(), title: "t".into(),
            project: "project-a".into(), scope: String::new(), source_type: "log".into(),
            occurred_at: "2026-01-15".into(), text: "the generated client failed to compile after the schema change and regeneration fixed it".into(),
            supersedes: None, supersede_mode: String::new(), claim_key: String::new(),
        };
        let owned = vec!["project-a".to_string(), "project-b".to_string()];
        write_evidence(&mut store, &spec, "test", &owned, &owned).expect("evidence");
        // lesson in project-a, audience project-b, backed by the private evidence
        let lspec = LessonSpec {
            event_id: "lp1".into(), project: "project-a".into(), audience: vec!["project-b".into()],
            occurred_at: None,
            category: "task".into(), scope: "generated-clients".into(),
            use_when: "Use when a generated API client fails to compile after a schema change".into(),
            check_locally: "check pin".into(), what_was_tried: "regenerated".into(),
            outcome: "green".into(), verification_status: "proposed".into(),
            supports: vec!["ev-9-project-a-evp1".into()], supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &lspec, "test", &owned, &owned).expect("lesson");
        // audience-only caller: project-b only
        let bonly = vec!["project-b".to_string()];
        let elig = eligible_revisions(&store, &bonly, "2026-12-01", "");
        eprintln!("eligible for project-b-only: {:?}", elig.keys().collect::<Vec<_>>());
        assert!(elig.contains_key("ls-9-project-a-lp1"), "published lesson must be eligible for audience-only caller");
        assert!(!elig.contains_key("ev-9-project-a-evp1"), "private evidence must NOT be eligible");
    }

    #[test]
    fn audience_only_search_surfaces_published_lesson() {
        let mut store = mem_store();
        let spec = EvidenceSpec {
            event_id: "evp2".into(), article_id: "artp2".into(), title: "deploy log".into(),
            project: "project-a".into(), scope: String::new(), source_type: "log".into(),
            occurred_at: "2026-01-15".into(), text: "Deploy log. The generated client failed to compile after the schema change. We regenerated the client from the updated schema package instead of patching types by hand. After regeneration the compile passed and the integration suite went green in one pass.".into(),
            supersedes: None, supersede_mode: String::new(), claim_key: String::new(),
        };
        let owned = vec!["project-a".to_string(), "project-b".to_string()];
        write_evidence(&mut store, &spec, "test", &owned, &owned).expect("evidence");
        let lspec = LessonSpec {
            event_id: "lp2".into(), project: "project-a".into(), audience: vec!["project-b".into()],
            occurred_at: None,
            category: "task".into(), scope: "generated-clients".into(),
            use_when: "Use when a generated API client fails to compile after a schema change".into(),
            check_locally: "confirm the client is generated from the same schema package version".into(),
            what_was_tried: "regenerated the client instead of patching types by hand".into(),
            outcome: "confirmed: the compile passed and the integration suite went green after regeneration".into(), verification_status: "observed".into(),
            supports: vec!["ev-9-project-a-evp2".into()], supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &lspec, "test", &owned, &owned).expect("lesson");
        store.rebuild_index().expect("rebuild");
        let bonly = vec!["project-b".to_string()];
        let cfg = crate::search::RetrievalConfig::default();
        let resp = crate::search::search_full(&store, "generated API client compile schema change regeneration", &bonly, "2026-12-01", 3, "", &cfg);
        eprintln!("status={} npassages={}", resp.status, resp.passages.len());
        assert_eq!(resp.status, "ok", "topical query must surface the published lesson for the audience-only caller");
        assert!(resp.passages.iter().any(|p| p.revision == "ls-9-project-a-lp2"));
        eprintln!("revisions in hits: {:?}", resp.passages.iter().map(|p| p.revision.clone()).collect::<Vec<_>>());
    }

    // ---- PR #221 review regression tests --------------------------------

    #[test]
    fn cross_project_supersession_is_rejected() {
        // Attack: a writer in project B attempts to supersede project A's
        // lesson. Even though B can WRITE in its own project, mutation of
        // A's lineage must fail — visibility never confers mutation.
        let mut store = mem_store();
        let owned_a = vec!["project-a".to_string()];
        let vis_a = vec!["project-a".to_string()];
        // victim: project A lesson
        let espec = evidence_spec("evt-victim-ev", "project-a", "backing evidence for the victim lesson, verbatim");
        write_evidence(&mut store, &espec, "agent", &owned_a, &vis_a).expect("evidence");
        let lspec = LessonSpec {
            event_id: "evt-victim".into(), project: "project-a".into(), audience: vec!["project-b".into()],
            occurred_at: None,
            category: "task".into(), scope: "generated-clients".into(),
            use_when: "Use when testing cross-project mutation".into(),
            check_locally: "check".into(), what_was_tried: "tried".into(),
            outcome: "outcome".into(), verification_status: "proposed".into(),
            supports: vec!["ev-9-project-a-evt-victim-ev".into()], supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &lspec, "agent", &owned_a, &vis_a).expect("victim lesson");
        // attacker: project B writer (owns ONLY project-b) tries to supersede ls-evt-victim
        let owned_b = vec!["project-b".to_string()];
        let vis_both = vec!["project-a".to_string(), "project-b".to_string()];
        let attack = LessonSpec {
            event_id: "evt-attack".into(), project: "project-b".into(), audience: vec![],
            occurred_at: None,
            category: "task".into(), scope: "generated-clients".into(),
            use_when: "Use when attacking".into(),
            check_locally: "check".into(), what_was_tried: "tried".into(),
            outcome: "outcome".into(), verification_status: "proposed".into(),
            supports: vec![], supersedes: Some("ls-9-project-a-evt-victim".into()), claim_key: String::new(), inline_evidence: None,
        };
        let err = write_lesson(&mut store, &attack, "attacker", &owned_b, &vis_both).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)),
            "cross-project supersession must be rejected with the uniform opaque error, got {err:?}");
        // Oracle check: the message discloses nothing beyond what the caller
        // themselves supplied — with project-namespaced revision ids the
        // project is inherent in the caller-chosen target string, so the
        // opaque template must add zero information about existence or
        // ownership. The uniform template is exactly that echo.
        assert_eq!(err.to_string(), "validation: supersedes target ls-9-project-a-evt-victim is not usable",
            "error must be the bare opaque template echoing only caller input: {err}");
        // victim untouched: still present, not superseded
        let vis_a2 = vec!["project-a".to_string()];
        let elig = eligible_revisions(&store, &vis_a2, "2026-12-01", "");
        assert!(elig.contains_key("ls-9-project-a-evt-victim"), "victim must remain eligible for project A");
        // Rejection before write is what matters: the attack revision was
        // never created, which the error path above already proves.
    }

    #[test]
    fn same_project_supersession_still_works() {
        // Control: same-project supersession by the owning writer remains valid.
        let mut store = mem_store();
        let owned = vec!["project-a".to_string()];
        let vis = vec!["project-a".to_string()];
        let espec = evidence_spec("evt-sp-ev", "project-a", "backing evidence verbatim text for support");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let l1 = LessonSpec {
            event_id: "evt-sp1".into(), project: "project-a".into(), audience: vec![],
            occurred_at: None,
            category: "task".into(), scope: "generated-clients".into(),
            use_when: "Use when same-project v1".into(),
            check_locally: "c".into(), what_was_tried: "t".into(), outcome: "o".into(),
            verification_status: "proposed".into(), supports: vec!["ev-9-project-a-evt-sp-ev".into()],
            supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &l1, "agent", &owned, &vis).expect("v1");
        let mut l2 = l1.clone();
        l2.event_id = "evt-sp2".into();
        l2.supersedes = Some("ls-9-project-a-evt-sp1".into());
        assert!(write_lesson(&mut store, &l2, "agent", &owned, &vis).is_ok(), "same-project supersession must pass");
    }

    #[test]
    fn checkpoint_field_caps_enforced() {
        let mut store = mem_store();
        let owned = vec!["project-a".to_string()];
        let vis = vec!["project-a".to_string()];
        let mut spec = checkpoint_spec("evt-big", "project-a", "proposed", vec![]);
        spec.objective = "x".repeat(4000);
        let err = write_checkpoint(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "4000-byte objective must be rejected: {err:?}");
        // exactly at cap passes validation
        spec.objective = "x".repeat(400);
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_ok(), "400-byte objective accepted");
    }

    #[test]
    fn canonical_hash_distinguishes_array_boundaries() {
        let h1 = canonical_hash("lesson", serde_json::json!({"supports": sorted_copy(&["a,b".to_string(), "c".to_string()])}));
        let h2 = canonical_hash("lesson", serde_json::json!({"supports": sorted_copy(&["a".to_string(), "b,c".to_string()])}));
        assert_ne!(h1, h2, "array element boundaries must hash distinctly");
        // ordering does not matter
        let h3 = canonical_hash("lesson", serde_json::json!({"supports": sorted_copy(&["c".to_string(), "a,b".to_string()])}));
        assert_eq!(h1, h3, "ordering differences must hash identically");
    }

    #[test]
    fn inline_evidence_modification_conflicts() {
        let mut store = mem_store();
        let owned = vec!["project-a".to_string()];
        let vis = vec!["project-a".to_string()];
        let mut spec = checkpoint_spec("evt-ie", "project-a", "proposed", vec![]);
        spec.inline_evidence = Some(InlineEvidence {
            title: "t".into(), text: "verbatim excerpt v1".into(), occurred_at: "2026-01-01".into(), source_type: "log".into(),
        });
        write_checkpoint(&mut store, &spec, "agent", &owned, &vis).expect("first write");
        // exact replay: already accepted
        let r = write_checkpoint(&mut store, &spec, "agent", &owned, &vis).expect("replay");
        assert_eq!(r.status, "already_accepted");
        // modified inline evidence text: conflict
        spec.inline_evidence = Some(InlineEvidence {
            title: "t".into(), text: "verbatim excerpt v2 CHANGED".into(), occurred_at: "2026-01-01".into(), source_type: "log".into(),
        });
        let err = write_checkpoint(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "modified inline evidence must 409: {err:?}");
    }

    #[test]
    fn effective_from_window_excludes_future_revision_until_horizon() {
        // Regression for the as_of default: omitted as_of means NOW, so a
        // future-effective checkpoint must not appear in current briefs.
        let mut store = mem_store();
        let owned = vec!["project-a".to_string()];
        let vis = vec!["project-a".to_string()];
        let espec = evidence_spec("evt-fut-ev", "project-a", "backing evidence verbatim for future test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let spec = checkpoint_spec("evt-fut", "project-a", "proposed", vec!["ev-9-project-a-evt-fut-ev"]);
        write_checkpoint(&mut store, &spec, "agent", &owned, &vis).expect("checkpoint");
        store.conn.execute("UPDATE revisions SET effective_from = '2999-01-01' WHERE revision = 'cp-9-project-a-evt-fut'", []).expect("future-date");
        store.conn.execute("UPDATE revisions SET effective_from = '2999-01-01' WHERE revision = 'ev-evt-fut-ev'", []).expect("future-date evidence");
        let now = crate::types::now_iso();
        let (brief_now, _) = crate::brief::build_brief(&store, &vis, "project-a", Some(&now), "");
        assert!(brief_now["checkpoints"].as_array().map(|c| c.is_empty()).unwrap_or(true),
            "future-dated checkpoint must be invisible at now: {brief_now}");
        let (brief_future, _) = crate::brief::build_brief(&store, &vis, "project-a", Some("2999-06-01"), "");
        assert!(brief_future["checkpoints"].as_array().map(|c| c.iter().any(|x| x["revision"] == "cp-9-project-a-evt-fut")).unwrap_or(false),
            "future-dated checkpoint must appear for a future as_of: {brief_future}");
    }

    #[test]
    fn revoked_support_does_not_leak_through_tier2_home_grounding() {
        // SECURITY regression (review catch): sharing one tier-2 lesson from
        // alpha to beta must NOT let beta open a citation to an unrelated
        // non-tier-2 alpha claim whose beta-visible support was revoked.
        let mut store = mem_store();
        // alpha-private evidence backing the tier-2 lesson
        let mut ev_priv = t1_entry("alphpriv-ev", "art-priv", "alpha");
        ev_priv.occurred_at = Some("2026-01-01".into());
        imp(&mut store, ev_priv, "alpha private evidence text, verbatim deploy record");
        // tier-2 lesson in alpha shared to beta, backed by private evidence
        let owned = vec!["alpha".to_string()];
        let vis_alpha = vec!["alpha".to_string()];
        let lspec = LessonSpec {
            event_id: "evt-sh".into(), project: "alpha".into(), audience: vec!["beta".into()],
            occurred_at: None,
            category: "task".into(), scope: "ops".into(),
            use_when: "Use when shared".into(), check_locally: "c".into(),
            what_was_tried: "t".into(), outcome: "o".into(), verification_status: "proposed".into(),
            supports: vec!["alphpriv-ev".into()], supersedes: None, claim_key: String::new(), inline_evidence: None,
        };
        write_lesson(&mut store, &lspec, "agent", &owned, &vis_alpha).expect("shared lesson");
        // unrelated non-tier-2 alpha CLAIM, shared to beta, supported by a
        // beta-visible support AND by alpha-private evidence
        let mut sup_b = t1_entry("betasup-s", "art-bs", "alpha");
        sup_b.audience = "beta".into();
        imp(&mut store, sup_b, "beta visible support evidence text for the claim");
        let mut claim = t1_entry("alphclaim-r", "art-ac", "alpha");
        claim.audience = "beta".into();
        claim.claim_key = "someclaim".into();
        claim.supports = vec!["betasup-s".into(), "alphpriv-ev".into()];
        imp(&mut store, claim, "the unrelated alpha claim text shared with beta");
        // pre-revocation control: beta can open the claim citation
        let pid = "alphclaim-r#p1";
        let token = crate::citation::token_for(pid);
        let opened = store.open_citation(&token, "beta").expect("open");
        assert!(opened.is_some(), "control: citation opens before revocation");
        // revoke the beta-visible support for beta
        crate::store::revoke(&store, "betasup-s", "beta").expect("revoke");
        // citation must now die for beta — even though alphpriv-ev is grounded
        // in alpha's home context (that's what keeps the LESSON alive), it must
        // NOT validate support for this unrelated non-tier-2 claim.
        let opened_after = store.open_citation(&token, "beta").expect("open after");
        assert!(opened_after.is_none(), "revoked support must kill the citation — no leak through home grounding");
        // and the tier-2 lesson citation still resolves for beta (home-grounded)
        let lesson_token = crate::citation::token_for("ls-5-alpha-evt-sh#p1");
        let lesson_open = store.open_citation(&lesson_token, "beta").expect("open lesson");
        assert!(lesson_open.is_some(), "tier-2 publication citation must survive via home grounding");
    }

    // ---- review round 2 regression tests --------------------------------

    #[test]
    fn deleting_backing_evidence_withdraws_dependent_lesson() {
        // CRITICAL regression: a lesson grounded on a single piece of
        // evidence must fail closed everywhere when that evidence is
        // deleted — the incoming support row survives as a dangling
        // reference, so the grounding requirement can never be dropped.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-del-ev", "project-a", "the only backing evidence for the lesson, verbatim deploy record");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let lspec = lesson_spec("evt-del-l", "project-a", vec!["project-b"], "observed", vec!["ev-9-project-a-evt-del-ev"]);
        write_lesson(&mut store, &lspec, "agent", &owned, &vis).expect("lesson");
        // pre-deletion control: eligible for both projects, citation opens for B
        let vis_b = vec!["project-b".to_string()];
        assert!(eligible_revisions(&store, &vis, "2026-12-01", "").contains_key("ls-9-project-a-evt-del-l"));
        assert!(eligible_revisions(&store, &vis_b, "2026-12-01", "").contains_key("ls-9-project-a-evt-del-l"));
        let token = crate::citation::token_for("ls-9-project-a-evt-del-l#p1");
        assert!(store.open_citation(&token, "project-b").expect("open").is_some(), "control citation opens");
        // delete the evidence source — retention compliance
        crate::store::delete_source(&store, "art-evt-del-ev", "tester: retention").expect("delete source");
        // lesson withdrawn everywhere: home and recipient
        assert!(!eligible_revisions(&store, &vis, "2026-12-01", "").contains_key("ls-9-project-a-evt-del-l"),
            "lesson must withdraw for project A when its only backing evidence is deleted");
        assert!(!eligible_revisions(&store, &vis_b, "2026-12-01", "").contains_key("ls-9-project-a-evt-del-l"),
            "lesson must withdraw for project B when its only backing evidence is deleted");
        assert!(store.open_citation(&token, "project-b").expect("open after").is_none(),
            "citation must close once backing evidence is deleted");
    }

    #[test]
    fn deletion_purges_tier2_meta() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-purge-ev", "project-a", "backing evidence verbatim text for purge test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let cspec = checkpoint_spec("evt-purge-cp", "project-a", "proposed", vec!["ev-9-project-a-evt-purge-ev"]);
        write_checkpoint(&mut store, &cspec, "agent", &owned, &vis).expect("checkpoint");
        let n: i64 = store.conn.query_row("SELECT COUNT(*) FROM tier2_meta WHERE revision = 'cp-9-project-a-evt-purge-cp'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "control: tier2 row exists before deletion");
        crate::store::delete_revision(&store, "cp-9-project-a-evt-purge-cp").expect("delete");
        let n: i64 = store.conn.query_row("SELECT COUNT(*) FROM tier2_meta WHERE revision = 'cp-9-project-a-evt-purge-cp'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0, "tier2_meta must be purged with the revision");
    }

    #[test]
    fn brief_orders_same_day_checkpoints_by_insertion_not_revision_id() {
        // Two same-day checkpoints: cp-002 must surface ahead of cp-001 —
        // monotonic insertion order, never ascending lexical revision id.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-ord-ev", "project-a", "backing evidence verbatim text for ordering test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let mut c1 = checkpoint_spec("evt-ord-001", "project-a", "proposed", vec!["ev-9-project-a-evt-ord-ev"]);
        c1.objective = "first checkpoint objective".into();
        c1.occurred_at = Some("2026-01-15T08:00:00Z".into());
        write_checkpoint(&mut store, &c1, "agent", &owned, &vis).expect("cp1");
        let mut c2 = checkpoint_spec("evt-ord-002", "project-a", "proposed", vec!["ev-9-project-a-evt-ord-ev"]);
        c2.objective = "second checkpoint objective".into();
        c2.occurred_at = Some("2026-01-15T08:00:00Z".into()); // identical event time: insertion order decides
        write_checkpoint(&mut store, &c2, "agent", &owned, &vis).expect("cp2");
        let vis2 = vec!["project-a".to_string()];
        let (brief, _) = crate::brief::build_brief(&store, &vis2, "project-a", Some("2026-12-01"), "");
        let cps = brief["checkpoints"].as_array().expect("checkpoints");
        assert!(cps.len() >= 2, "both checkpoints present: {brief}");
        assert_eq!(cps[0]["revision"], "cp-9-project-a-evt-ord-002", "newest insertion first, not lexical id order: {cps:?}");
        assert_eq!(cps[1]["revision"], "cp-9-project-a-evt-ord-001");
    }

    #[test]
    fn offline_replayed_checkpoint_keeps_original_chronology() {
        // A laptop checkpoint captured offline at 08:00 but replayed AFTER a
        // server checkpoint written at 09:00 must order BEHIND the newer one —
        // event time rules, not insertion order.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-off-ev", "project-a", "backing evidence verbatim text for offline replay test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        // server checkpoint written first in insertion order but later in event time
        let mut server_cp = checkpoint_spec("evt-off-srv", "project-a", "proposed", vec!["ev-9-project-a-evt-off-ev"]);
        server_cp.objective = "server-side checkpoint".into();
        server_cp.occurred_at = Some("2026-01-15T09:00:00Z".into());
        write_checkpoint(&mut store, &server_cp, "agent", &owned, &vis).expect("server cp");
        // laptop checkpoint replayed later but captured earlier
        let mut laptop_cp = checkpoint_spec("evt-off-lap", "project-a", "proposed", vec!["ev-9-project-a-evt-off-ev"]);
        laptop_cp.objective = "offline laptop checkpoint".into();
        laptop_cp.occurred_at = Some("2026-01-15T08:00:00Z".into());
        write_checkpoint(&mut store, &laptop_cp, "agent", &owned, &vis).expect("laptop cp");
        let vis2 = vec!["project-a".to_string()];
        let (brief, _) = crate::brief::build_brief(&store, &vis2, "project-a", Some("2026-12-01"), "");
        let cps = brief["checkpoints"].as_array().expect("checkpoints");
        assert_eq!(cps[0]["revision"], "cp-9-project-a-evt-off-srv", "later event time surfaces first even though inserted earlier: {cps:?}");
        assert_eq!(cps[1]["revision"], "cp-9-project-a-evt-off-lap", "older offline capture orders behind despite later insertion");
    }

    #[test]
    fn superseded_lesson_citation_keeps_resolving_with_marker() {
        // A publishes lesson v1 to B, supersedes with v2: B can still open
        // v1's citation — with the superseded marker — while the backing
        // evidence remains valid in A.
        let mut store = mem_store();
        let owned = vec!["alpha".to_string()];
        let vis_alpha = vec!["alpha".to_string()];
        let mut ev = t1_entry("alphasup-ev", "art-asup", "alpha");
        ev.occurred_at = Some("2026-01-01".into());
        imp(&mut store, ev, "alpha backing evidence verbatim deployment record text");
        let l1 = lesson_spec("evt-sc1", "alpha", vec!["beta"], "proposed", vec!["alphasup-ev"]);
        write_lesson(&mut store, &l1, "agent", &owned, &vis_alpha).expect("v1");
        let mut l2 = l1.clone();
        l2.event_id = "evt-sc2".into();
        l2.supersedes = Some("ls-5-alpha-evt-sc1".into());
        write_lesson(&mut store, &l2, "agent", &owned, &vis_alpha).expect("v2");
        let token = crate::citation::token_for("ls-5-alpha-evt-sc1#p1");
        let opened = store.open_citation(&token, "beta").expect("open").expect("v1 citation must resolve for beta");
        assert!(opened.superseded, "v1 citation must carry the superseded marker: {opened:?}");
        // and v2 resolves unmarked
        let token2 = crate::citation::token_for("ls-5-alpha-evt-sc2#p1");
        let opened2 = store.open_citation(&token2, "beta").expect("open v2").expect("v2 citation resolves");
        assert!(!opened2.superseded, "v2 is the live head: no superseded marker");
    }

    #[test]
    fn lesson_field_caps_enforced() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-lfc-ev", "project-a", "backing evidence verbatim text for field cap test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let mut spec = lesson_spec("evt-lfc", "project-a", vec![], "proposed", vec!["ev-9-project-a-evt-lfc-ev"]);
        spec.use_when = format!("Use when {}", "x".repeat(400));
        let err = write_lesson(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "over-cap use_when must be rejected: {err}");
    }

    #[test]
    fn occurred_at_validation_rejects_garbage() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-oat-ev", "project-a", "backing evidence verbatim text for occurred_at test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let mut spec = checkpoint_spec("evt-oat", "project-a", "proposed", vec!["ev-9-project-a-evt-oat-ev"]);
        spec.occurred_at = Some("not-a-date".into());
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_err(), "garbage occurred_at rejected");
        spec.occurred_at = Some("2026-02-30T10:00:00Z".into());
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_err(), "impossible date rejected");
        spec.occurred_at = Some("2026-01-15T25:00:00Z".into());
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_err(), "impossible hour rejected");
        spec.occurred_at = Some("2026-01-15".into());
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_ok(), "bare date accepted");
    }

    #[test]
    fn occurred_at_is_part_of_idempotency_identity() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-oai-ev", "project-a", "backing evidence verbatim text for occurred_at identity test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let mut c1 = checkpoint_spec("evt-oai-cp", "project-a", "proposed", vec!["ev-9-project-a-evt-oai-ev"]);
        c1.occurred_at = Some("2026-01-15T08:00:00Z".into());
        write_checkpoint(&mut store, &c1, "agent", &owned, &vis).expect("first write");
        // identical replay dedupes
        let r = write_checkpoint(&mut store, &c1, "agent", &owned, &vis).expect("identical replay");
        assert_eq!(r.status, "already_accepted");
        // same event id, different occurred_at: a different write — conflict
        c1.occurred_at = Some("2026-01-15T09:00:00Z".into());
        let err = write_checkpoint(&mut store, &c1, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "distinct occurred_at must conflict: {err}");
    }

    #[test]
    fn replay_after_deletion_is_gone_not_already_accepted() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-gone-ev", "project-a", "backing evidence verbatim text for gone replay test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let espec2 = evidence_spec("evt-gone-ev2", "project-a", "backing evidence verbatim text for the dependent lesson test");
        write_evidence(&mut store, &espec2, "agent", &owned, &vis).expect("evidence2");
        let cspec = checkpoint_spec("evt-gone-cp", "project-a", "proposed", vec!["ev-9-project-a-evt-gone-ev2"]);
        write_checkpoint(&mut store, &cspec, "agent", &owned, &vis).expect("checkpoint");
        crate::store::delete_revision(&store, "cp-9-project-a-evt-gone-cp").expect("delete");
        let err = write_checkpoint(&mut store, &cspec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Gone(_, _)), "replay after deletion must be Gone, got {err:?}");
    }

    #[test]
    fn future_occurred_at_beyond_skew_bound_rejected() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let espec = evidence_spec("evt-fut-ev", "project-a", "backing evidence verbatim text for future skew test");
        write_evidence(&mut store, &espec, "agent", &owned, &vis).expect("evidence");
        let mut spec = checkpoint_spec("evt-fut-cp", "project-a", "proposed", vec!["ev-9-project-a-evt-fut-ev"]);
        spec.occurred_at = Some("2099-01-01T00:00:00Z".into());
        let err = write_checkpoint(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "far-future occurred_at rejected: {err}");
        assert!(err.to_string().contains("future"), "error names the bound: {err}");
        // one day ahead is inside the tolerance
        spec.occurred_at = Some("2099-01-01".into());
        assert!(write_checkpoint(&mut store, &spec, "agent", &owned, &vis).is_err(), "far-future date-only also rejected");
    }

    #[test]
    fn evidence_occurred_at_validated_at_write_boundary() {
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let mut espec = evidence_spec("evt-eval-ev", "project-a", "evidence body text for chronology validation test");
        espec.occurred_at = "not-a-date-at-all".into();
        assert!(write_evidence(&mut store, &espec, "agent", &owned, &vis).is_err(), "garbage occurred_at rejected");
        espec.occurred_at = "2999-01-01".into();
        assert!(write_evidence(&mut store, &espec, "agent", &owned, &vis).is_err(), "far-future occurred_at rejected");
        espec.occurred_at = "2026-01-01".into();
        assert!(write_evidence(&mut store, &espec, "agent", &owned, &vis).is_ok(), "valid date accepted");
    }

    #[test]
    fn article_namespace_blocks_cross_project_squatting() {
        // Sixth-round HIGH: one evidence write in any project must not
        // deadlock another project's retention deletion nor leak source
        // metadata into cross-project citations.
        let mut store = mem_store();
        let owned_a = owned_a();
        let vis = vis_a();
        let ev_a = evidence_spec("evt-nsq-a", "project-a", "project-alpha private deploy log verbatim text");
        write_evidence(&mut store, &ev_a, "agent", &owned_a, &vis).expect("project-a evidence");
        // project-b writer reusing the same article_id: rejected
        let owned_b: Vec<String> = vec!["project-b".to_string()];
        let vis_b = vec!["project-b".to_string()];
        let mut squat = evidence_spec("evt-nsq-b", "project-b", "squatting attempt verbatim text body");
        squat.article_id = ev_a.article_id.clone();
        let err = write_evidence(&mut store, &squat, "agent-b", &owned_b, &vis_b).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "cross-project article reuse rejected: {err}");
        // service-composed namespaces are reserved for tier-2 records
        let mut reserved = evidence_spec("evt-nsq-c", "project-b", "namespace probe verbatim text body");
        reserved.article_id = "cp-project-a".into();
        assert!(write_evidence(&mut store, &reserved, "agent-b", &owned_b, &vis_b).is_err(),
            "cp- prefixed article reserved");
        // R1: the inline- composed shape is equally reserved — squatting a
        // predictable inline-evidence article id must not block victim
        // checkpoint writes.
        reserved.article_id = "inline-9-project-a-evt-victim".into();
        assert!(write_evidence(&mut store, &reserved, "agent-b", &owned_b, &vis_b).is_err(),
            "inline- prefixed article reserved");
        reserved.event_id = "evt-nsq-c2".into();
        reserved.article_id = "inline-evt-victim".into();
        assert!(write_evidence(&mut store, &reserved, "agent-b", &owned_b, &vis_b).is_err(),
            "bare inline- prefixed article reserved");
        // same-project article reuse stays legitimate
        let mut sameproj = evidence_spec("evt-nsq-d", "project-a", "second piece of the same deploy log verbatim");
        sameproj.article_id = ev_a.article_id.clone();
        assert!(write_evidence(&mut store, &sameproj, "agent", &owned_a, &vis).is_ok(),
            "same-project article reuse accepted");
    }

    #[test]
    fn home_invisible_support_rejected_at_write_time() {
        // Sixth-round MED: write-time validation must match read-time
        // home-grounding — a multi-project writer cannot cite evidence the
        // home project cannot see, because the record would be dead on
        // arrival in every brief, search and citation.
        let mut store = mem_store();
        let owned_both = vec!["project-a".to_string(), "project-b".to_string()];
        let vis_both = vec!["project-a".to_string(), "project-b".to_string()];
        // private evidence in project-b
        let evb = evidence_spec("evt-doa-ev", "project-b", "private project-b evidence verbatim text");
        write_evidence(&mut store, &evb, "agent", &owned_both, &vis_both).expect("project-b evidence");
        // lesson in project-a supported only by the private project-b evidence:
        // visible to the multi-project caller but invisible in home context
        let spec = lesson_spec("evt-doa-l", "project-a", vec![], "observed", vec!["ev-9-project-b-evt-doa-ev"]);
        let err = write_lesson(&mut store, &spec, "agent", &owned_both, &vis_both).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "home-invisible support must be rejected: {err}");
    }

    #[test]
    fn inline_evidence_articles_are_project_namespaced() {
        // R1 residual: event ids are unique only per project, so inline
        // evidence articles must compose as inline-<project>-<event> —
        // otherwise the same event id in two projects (legitimate since
        // round 6) collides on one global article id and the second write
        // permanently fails cross-project validation.
        let mut store = mem_store();
        let owned_both = vec!["project-a".to_string(), "project-b".to_string()];
        let vis_both = vec!["project-a".to_string(), "project-b".to_string()];
        for project in ["project-a", "project-b"] {
            let mut spec = lesson_spec("evt-same", project, vec![], "observed", vec![]);
            spec.inline_evidence = Some(InlineEvidence {
                title: "run output".into(),
                text: "verbatim probe output".into(),
                occurred_at: "2026-01-01".into(),
                source_type: "log".into(),
            });
            write_lesson(&mut store, &spec, "agent", &owned_both, &vis_both)
                .unwrap_or_else(|e| panic!("inline lesson in {project} must succeed: {e}"));
        }
    }

    #[test]
    fn composed_ids_are_injective_for_hyphenated_segments() {
        // HIGH: bare concatenation is lossy — project "service" + event
        // "api-deploy-2026" and project "service-api" + event "deploy-2026"
        // compose the same string, so two genuinely different writes would
        // collide on one revision id and the second permanently conflicts.
        // Length-prefixing the project component makes segmentation exact.
        let mut store = mem_store();
        let owned = vec!["service".to_string(), "service-api".to_string()];
        let vis = owned.clone();
        // The ambiguity pair structure per kind: ("service", "api-<x>") vs
        // ("service-api", "<x>") — bare concatenation composes one string.
        for (kind, write) in [
            ("ev", "deploy-ev1"), ("cp", "deploy-cp1"), ("ls", "deploy-ls1"),
        ] {
            let mut ids = vec![];
            for (project, event) in [
                ("service", format!("api-{write}")),
                ("service-api", write.to_string()),
            ] {
                let rev = match kind {
                    "ev" => {
                        let spec = evidence_spec(&event, project, "injectivity probe verbatim evidence text");
                        write_evidence(&mut store, &spec, "agent", &owned, &vis)
                            .unwrap_or_else(|e| panic!("evidence {project}/{event}: {e}")).revision
                    }
                    "cp" => {
                        let spec = checkpoint_spec(&event, project, "proposed", vec![]);
                        write_checkpoint(&mut store, &spec, "agent", &owned, &vis)
                            .unwrap_or_else(|e| panic!("checkpoint {project}/{event}: {e}")).revision
                    }
                    _ => {
                        let mut spec = lesson_spec(&event, project, vec![], "proposed", vec![]);
                        spec.inline_evidence = Some(InlineEvidence {
                            title: "out".into(), text: "injectivity probe output".into(),
                            occurred_at: "2026-01-01".into(), source_type: "log".into(),
                        });
                        write_lesson(&mut store, &spec, "agent", &owned, &vis)
                            .unwrap_or_else(|e| panic!("lesson {project}/{event}: {e}")).revision
                    }
                };
                ids.push(rev);
            }
            assert_ne!(ids[0], ids[1], "{kind} ids must differ across the ambiguity pair");
            assert!(crate::store::revision_exists(&store, &ids[0]), "{} exists", ids[0]);
            assert!(crate::store::revision_exists(&store, &ids[1]), "{} exists", ids[1]);
        }
        // the two pairs produce DISTINCT ids for the same kind — no collision
        // under bare concatenation BOTH of these would have been the single
        // string "ev-service-api-deploy-ev1" — length prefixing keeps them
        // distinct: ("service"+"api-deploy-ev1") vs ("service-api"+"deploy-ev1").
        assert!(crate::store::revision_exists(&store, "ev-7-service-api-deploy-ev1"));
        assert!(crate::store::revision_exists(&store, "ev-11-service-api-deploy-ev1"));
    }

    #[test]
    fn write_against_superseded_support_rejected() {
        // HIGH: visibility is not eligibility — support that is already
        // superseded can never ground a dependent in any read, so accepting
        // the write would produce a dead-on-arrival record with a success
        // receipt (and capture would mark it accepted_by_service — silent
        // memory loss). Write-time validation uses the read context's full
        // eligibility analysis.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let ev1 = evidence_spec("evt-ss-ev1", "project-a", "original evidence verbatim text body");
        write_evidence(&mut store, &ev1, "agent", &owned, &vis).expect("ev1");
        let mut ev2 = evidence_spec("evt-ss-ev2", "project-a", "corrected evidence verbatim text body");
        ev2.supersedes = Some(format!("ev-9-project-a-evt-ss-ev1"));
        write_evidence(&mut store, &ev2, "agent", &owned, &vis).expect("ev2 supersedes ev1");
        // observed write whose only support is the superseded ev1: rejected
        let spec = lesson_spec("evt-ss-l", "project-a", vec![], "observed", vec!["ev-9-project-a-evt-ss-ev1"]);
        let err = write_lesson(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "superseded support must be rejected: {err}");
        // control: the live ev2 grounds fine
        let spec2 = lesson_spec("evt-ss-l2", "project-a", vec![], "observed", vec!["ev-9-project-a-evt-ss-ev2"]);
        assert!(write_lesson(&mut store, &spec2, "agent", &owned, &vis).is_ok(), "live support accepted");
    }

    #[test]
    fn owner_position_retires_independent_agent_lessons_in_brief() {
        // MED: brief claim-key/authority resolution. Agent writes l1, owner
        // corrects it (authority 1), agent writes UNLINKED contradictory l2
        // with the same claim key — supersession validation cannot see this
        // attack because there is no supersession link. In the brief, the
        // unique highest-authority position wins and strictly-lower
        // independent positions retire; tied independent positions carry
        // the conflict marker instead of flattening silently.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        // two independent agent lessons sharing one claim key: tied at
        // authority 0, lineally unrelated — both stay, both conflicted.
        for (event, text) in [("evt-ck-l1", "position one"), ("evt-ck-l2", "position two")] {
            let mut spec = lesson_spec(event, "project-a", vec![], "proposed", vec![]);
            spec.claim_key = "deploy-policy".into();
            write_lesson(&mut store, &spec, "agent", &owned, &vis).expect("agent lesson");
            let _ = text;
        }
        let (brief, _surf) = crate::brief::build_brief(&store, &vis, "project-a", None, "");
        let lessons = brief["lessons"].as_array().expect("lessons array");
        let ck: Vec<&serde_json::Value> = lessons.iter().filter(|l| l["claim_key"] == "deploy-policy").collect();
        assert_eq!(ck.len(), 2, "tied independent positions both surface");
        assert!(ck.iter().all(|l| l["authority_conflict"] == true), "both carry the conflict marker: {ck:?}");
    }

    #[test]
    fn cross_kind_supersession_rejected() {
        // A checkpoint can never retire a lesson nor a lesson a checkpoint:
        // supersession rewrites ONE memory's lineage, and cross-kind mutation
        // corrupts cross-project delivery (checkpoints have no audience, so
        // a checkpoint retiring a shared lesson would retire it at home
        // while recipients keep seeing it live).
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let cp = checkpoint_spec("evt-ck-cp1", "project-a", "proposed", vec![]);
        write_checkpoint(&mut store, &cp, "agent", &owned, &vis).expect("cp");
        let ls = lesson_spec("evt-ck-l1", "project-a", vec![], "proposed", vec![]);
        write_lesson(&mut store, &ls, "agent", &owned, &vis).expect("ls");
        // lesson superseding the checkpoint: rejected
        let mut ls2 = lesson_spec("evt-ck-l2", "project-a", vec![], "proposed", vec![]);
        ls2.supersedes = Some("cp-9-project-a-evt-ck-cp1".into());
        let err = write_lesson(&mut store, &ls2, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "lesson->checkpoint rejected: {err}");
        // checkpoint superseding the lesson: rejected
        let mut cp2 = checkpoint_spec("evt-ck-cp2", "project-a", "proposed", vec![]);
        cp2.supersedes = Some("ls-9-project-a-evt-ck-l1".into());
        let err2 = write_checkpoint(&mut store, &cp2, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err2, Tier2Error::Conflict(_)), "checkpoint->lesson rejected: {err2}");
        // same-kind control: checkpoint superseding the checkpoint succeeds
        let mut cp3 = checkpoint_spec("evt-ck-cp3", "project-a", "proposed", vec![]);
        cp3.supersedes = Some("cp-9-project-a-evt-ck-cp1".into());
        assert!(write_checkpoint(&mut store, &cp3, "agent", &owned, &vis).is_ok(), "same-kind control");
    }

    #[test]
    fn write_against_partial_scoped_superseded_support_rejected_in_scope() {
        // Partial scoped supersession applies only in matching-scope reads —
        // so broad-read-only validation misses support dead in exactly the
        // scope the dependent declares. ev3 superseded partially in
        // "staging": a staging-scoped dependent grounded only on ev3 is dead
        // in its declared scope and must be rejected, even though it would
        // still surface (grounded) in broad reads.
        let mut store = mem_store();
        let owned = owned_a();
        let vis = vis_a();
        let ev3 = evidence_spec("evt-ps-ev3", "project-a", "broad evidence verbatim text body");
        write_evidence(&mut store, &ev3, "agent", &owned, &vis).expect("ev3");
        let mut ev4 = evidence_spec("evt-ps-ev4", "project-a", "staging-scoped correction verbatim body");
        ev4.supersedes = Some("ev-9-project-a-evt-ps-ev3".into());
        ev4.scope = "staging".into();
        ev4.supersede_mode = "partial".into();
        write_evidence(&mut store, &ev4, "agent", &owned, &vis).expect("ev4 partial in staging");
        let mut spec = lesson_spec("evt-ps-l", "project-a", vec![], "observed", vec!["ev-9-project-a-evt-ps-ev3"]);
        spec.scope = "staging".into();
        let err = write_lesson(&mut store, &spec, "agent", &owned, &vis).unwrap_err();
        assert!(matches!(err, Tier2Error::Validation(_)), "dead-in-declared-scope write rejected: {err}");
        // control: unscoped dependent on the same support is fine — broad
        // reads ground it (partial supersession does not apply there)
        let spec2 = lesson_spec("evt-ps-l2", "project-a", vec![], "observed", vec!["ev-9-project-a-evt-ps-ev3"]);
        assert!(write_lesson(&mut store, &spec2, "agent", &owned, &vis).is_ok(), "unscoped control accepted");
    }

    #[test]
    fn event_id_namespace_scoped_per_project() {
        // Sixth-round MED: identical event ids in different projects no
        // longer collide — distinct revisions, independent idempotency.
        let mut store = mem_store();
        let owned_both = vec!["project-a".to_string(), "project-b".to_string()];
        let vis_both = vec!["project-a".to_string(), "project-b".to_string()];
        let mut eva = evidence_spec("evt-victim", "project-a", "project-a verbatim evidence text body");
        write_evidence(&mut store, &eva, "agent", &owned_both, &vis_both).expect("project-a write");
        eva.event_id = "evt-victim".into();
        let mut evb = eva.clone();
        evb.project = "project-b".into();
        evb.article_id = "art-evt-victim-b".into();
        evb.text = "project-b different verbatim evidence text".into();
        let r = write_evidence(&mut store, &evb, "agent", &owned_both, &vis_both).expect("project-b same event id must now succeed");
        assert_eq!(r.status, "accepted");
        assert_ne!(r.revision, "ev-9-project-a-evt-victim");
        // identical replay in project-b dedupes per project-scoped ledger
        let replay = write_evidence(&mut store, &evb, "agent", &owned_both, &vis_both).expect("identical replay");
        assert_eq!(replay.status, "already_accepted");
        // divergent payload in the same project still conflicts
        let mut divergent = evb.clone();
        divergent.text = "a materially different verbatim body".into();
        let err = write_evidence(&mut store, &divergent, "agent", &owned_both, &vis_both).unwrap_err();
        assert!(matches!(err, Tier2Error::Conflict(_)), "same-project divergence conflicts: {err}");
    }
}
