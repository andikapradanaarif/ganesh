use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub article_id: String,
    pub title: String,
    #[serde(default)]
    pub pageid: u64,
    pub revision: String,
    #[serde(default)]
    pub revision_url: String,
    #[serde(default)]
    pub publisher: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub license_url: String,
    #[serde(default)]
    pub permission: String,
    #[serde(default)]
    pub retrieved: String,
    pub bytes: u64,
    pub sha256: String,
    pub file: String,
    #[serde(default)]
    pub family: String,
    // ---- M2 lifecycle metadata (optional; M1 fixtures default cleanly) ----
    #[serde(default)]
    pub effective_from: Option<String>,
    #[serde(default)]
    pub effective_until: Option<String>,
    #[serde(default)]
    pub occurred_at: Option<String>,
    #[serde(default)]
    pub author: String,
    #[serde(default = "default_source_type")]
    pub source_type: String,
    #[serde(default = "default_project")]
    pub project: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub authority: i64,
    #[serde(default)]
    pub supersedes: Option<String>,
    /// "full" retires the predecessor in every scope; anything else is a
    /// partial scoped correction.
    #[serde(default)]
    pub supersede_mode: String,
    #[serde(default)]
    pub claim_key: String,
    /// Comma-separated extra projects allowed to read this revision. Empty
    /// means visible to its own project only (plus public-project rules).
    #[serde(default)]
    pub audience: String,
    /// Revisions supporting this one (multi-source claims).
    #[serde(default)]
    pub supports: Vec<String>,
}

fn default_source_type() -> String {
    "wiki".to_string()
}
fn default_project() -> String {
    "public".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    pub created: String,
    pub frame: String,
    pub seed: u64,
    pub exclusions: Vec<String>,
    pub sampling: String,
    pub snapshot_format: String,
    pub articles: Vec<ManifestEntry>,
}

/// Adaptive execution tier (M4-B). Ordered: L0 exact lexical fast-path,
/// L1 entity/temporal targeted lookup, L2 hybrid consensus, L3 cross-encoder
/// reranked hybrid, L4 deterministic multi-hop graph expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ExecutionTier {
    L0,
    L1,
    L2,
    L3,
    L4,
}

impl ExecutionTier {
    pub fn as_str(self) -> &'static str {
        match self {
            ExecutionTier::L0 => "L0",
            ExecutionTier::L1 => "L1",
            ExecutionTier::L2 => "L2",
            ExecutionTier::L3 => "L3",
            ExecutionTier::L4 => "L4",
        }
    }
}

/// Terminal or transitional disposition of one execution-tier step. Wire
/// strings are frozen snake_case exactly as the untyped M4-B literals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionOutcome {
    Satisfied,
    Escalated,
    Capped,
    Skipped,
}

impl ExecutionOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            ExecutionOutcome::Satisfied => "satisfied",
            ExecutionOutcome::Escalated => "escalated",
            ExecutionOutcome::Capped => "capped",
            ExecutionOutcome::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionStep {
    pub tier: ExecutionTier,
    pub outcome: ExecutionOutcome,
    /// Deterministic machine-readable reason (e.g. "exact_lexical_consensus",
    /// "entity_temporal_direct_hit", "hybrid_consensus", "reranked_sufficient",
    /// "multihop_expanded", "intent_requires_escalation", "low_coverage",
    /// "ambiguous_margin", "bm25_dense_disagreement", "strict_abstention_escalate",
    /// "conflict_detected", "uncovered_multipart_clause", "max_tier_reached", "no_candidates").
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionTrace {
    pub tier_executed: ExecutionTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tier: Option<ExecutionTier>,
    pub steps: Vec<ExecutionStep>,
    /// Distinct authorized cross-session L4 bridge candidates discovered.
    pub l4_candidates_found: usize,
    /// Distinct L4 bridge candidates that entered final selected passages.
    pub l4_passages_selected: usize,
    pub dense_used: bool,
    pub rerank_used: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    /// Informational label only — deserialized for envelope compatibility and
    /// then dropped: nothing in the server reads, logs, or acts on it, and it
    /// must never widen access (identity derives exclusively from the
    /// credential store). Retained in the wire format for existing clients.
    #[serde(default)]
    pub caller: Option<String>,
    /// Credential key resolved against the server policy. Never self-asserted
    /// project parameters — access derives only from this key.
    #[serde(default)]
    pub key: Option<String>,
    /// Historical read: ISO date (YYYY-MM-DD). Default = current time.
    #[serde(default)]
    pub as_of: Option<String>,
    /// Explicit applicability scope for scoped supersession (e.g. "staging",
    /// "canary", "eu"). Takes precedence over query-text scope derivation.
    #[serde(default)]
    pub scope: Option<String>,
    /// Telemetry-only recipient context: the project the caller is acting
    /// for in this interaction. Never affects read visibility — it exists so
    /// cross-project deliveries attribute to the project that actually
    /// received the memory, not the memory's home project. Validated against
    /// the credential's owned projects.
    #[serde(default)]
    pub active_project: Option<String>,
    /// Passages to return (default 3, up to 15 for multi-hop synthesis).
    #[serde(default)]
    pub top_k: Option<usize>,
    /// Opt-in diagnostic/soft-abstention mode: when acceptance abstains,
    /// return the already-eligible selected passages with explicit
    /// insufficient_context status/confidence instead of hiding them. Default false
    /// preserves the strict evidence contract byte-for-byte.
    #[serde(default)]
    pub include_abstained_passages: bool,
    /// Opt-in adaptive execution ladder (M4-B): when false the exact legacy
    /// retrieval pipeline runs bit-for-bit. Default false.
    #[serde(default)]
    pub adaptive: bool,
    /// Optional adaptive tier cap. Requires `adaptive: true` — the server
    /// rejects the combination with HTTP 400 so a caller can never believe
    /// retrieval is capped while the legacy pipeline actually runs.
    #[serde(default)]
    pub max_tier: Option<ExecutionTier>,
    /// Opt-in observability: populate `execution` on the response even when
    /// the legacy (non-adaptive) pipeline runs. Default false keeps the wire
    /// shape byte-identical for all existing callers.
    #[serde(default)]
    pub include_execution_trace: bool,
    /// Opt-in M4-C evidence-obligation certificate: when false the response
    /// carries no `completeness` field and the wire shape is byte-identical
    /// to pre-M4-C behavior.
    #[serde(default)]
    pub include_completeness: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PassageHit {
    pub rank: u32,
    pub passage_id: String,
    pub revision: String,
    pub article_id: String,
    pub section: String,
    pub text: String,
    pub citation: String,
    /// Applicability scope of the underlying revision (empty = unscoped).
    /// Required by the M2 provenance contract: a broad response can mix
    /// revisions with different applicability, and the caller must see which.
    #[serde(default)]
    pub scope: String,
    /// Provenance label: author with source-type qualification when both are
    /// known (e.g. "Melanie (conversational)").
    #[serde(default)]
    pub provenance: String,
    /// Start of the revision's applicable interval when known (YYYY-MM-DD).
    #[serde(default)]
    pub effective_from: String,
    /// End of the revision's applicable interval when known.
    #[serde(default)]
    pub effective_until: String,
    /// Event time of the underlying revision when known (RFC3339 UTC or
    /// YYYY-MM-DD). Reader-LLM benchmarks need the chronology explicitly;
    /// additive and defaulted so older cached/wire shapes still decode.
    #[serde(default)]
    pub occurred_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SearchResponse {
    /// "ok", "insufficient_context" or "conflicting_evidence"
    pub status: String,
    pub query: String,
    pub passages: Vec<PassageHit>,
    /// Calibrated confidence: "supported" | "uncertain" | "insufficient_context".
    #[serde(default)]
    pub confidence: String,
    /// Margin between the top-1 and top-2 cross-encoder scores (None when
    /// fewer than two candidates were ranked).
    #[serde(default)]
    pub top_margin: Option<f64>,
    /// The effective time this read answered for (ISO date).
    #[serde(default)]
    pub effective_time: String,
    /// Decision-boundary diagnostics, populated only when the server runs
    /// with MEM_DEBUG_RESPONSE=1 — calibration harness support, absent
    /// from production responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_margin: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idf_union_coverage: Option<f64>,
    /// Per-passage extractive-verifier detail (passage_id, margin, null_score,
    /// span_score, span) — calibration harness support, debug-gated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qa_passages: Option<Vec<serde_json::Value>>,
    /// Acceptance rationale exposed only in opt-in soft-abstention responses.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub abstention_reasons: Vec<String>,
    /// Adaptive execution observability (M4-B). Populated whenever the
    /// request set `adaptive` or `include_execution_trace`; omitted otherwise
    /// so default callers keep byte-identical wire responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionTrace>,
    /// M4-C evidence-obligation completeness certificate. Populated only
    /// when the request opted in with `include_completeness`; omitted
    /// otherwise so default callers keep byte-identical wire responses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completeness: Option<CompletenessCertificate>,
}

/// M4-C obligation kinds. Every generated obligation is exactly one of
/// these; the wire renders snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObligationKind {
    AcceptanceVerified,
    ConflictFree,
    ClauseCoverage,
    TemporalWindow,
    MultiSourceBreadth,
}

/// Whether one evidence obligation is met by the returned passages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObligationStatus {
    Satisfied,
    Missing,
    Unknown,
}

/// Roll-up completeness verdict. `Complete` requires an accepted (`ok`)
/// response with every generated obligation strictly satisfied. `Partial`
/// covers accepted responses with missing or unknown obligations,
/// `conflicting_evidence` responses bearing passages, and soft-abstained
/// responses with at least one satisfied content obligation. `Insufficient`
/// covers empty responses and abstained responses with zero satisfied
/// content obligations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletenessStatus {
    Complete,
    Partial,
    Insufficient,
}

/// One deterministic evidence obligation with the citations that satisfy
/// it. `supporting_citations` is always a subset of the response's own
/// passage citations — the certificate can never point at evidence the
/// caller did not receive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvidenceObligation {
    pub kind: ObligationKind,
    pub label: String,
    pub status: ObligationStatus,
    pub supporting_citations: Vec<String>,
    pub detail: String,
}

/// Orthogonal confidence dimensions backing the roll-up verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfidenceDimensions {
    pub lexical_coverage: f64,
    pub grounding_ok: bool,
    /// Some(true/false) when a temporal-window obligation decided alignment
    /// either way; None when temporal alignment could not be determined
    /// (undated passages) or no temporal obligation was generated.
    pub temporal_aligned: Option<bool>,
    /// "conflicting_evidence" | "abstained" | "consistent".
    pub consistency: String,
    pub completeness: CompletenessStatus,
}

/// The M4-C completeness certificate: a deterministic, purely in-memory
/// accounting of which evidence obligations the returned passages satisfy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletenessCertificate {
    pub status: CompletenessStatus,
    pub intent: String,
    pub obligations: Vec<EvidenceObligation>,
    pub satisfied_count: usize,
    pub missing_count: usize,
    pub unknown_count: usize,
    pub dimensions: ConfidenceDimensions,
}

impl CompletenessCertificate {
    /// Structural self-consistency invariant: the counts partition the
    /// obligation list exactly, per-status counts match the obligations
    /// themselves, and every supporting citation points at a passage the
    /// caller actually received (never phantom evidence).
    pub fn is_consistent(&self, resp: &SearchResponse) -> bool {
        if self.satisfied_count + self.missing_count + self.unknown_count != self.obligations.len() {
            return false;
        }
        let count = |status: ObligationStatus| self.obligations.iter().filter(|o| o.status == status).count();
        if count(ObligationStatus::Satisfied) != self.satisfied_count
            || count(ObligationStatus::Missing) != self.missing_count
            || count(ObligationStatus::Unknown) != self.unknown_count
        {
            return false;
        }
        let returned: std::collections::HashSet<&str> = resp.passages.iter().map(|p| p.citation.as_str()).collect();
        self.obligations
            .iter()
            .all(|o| o.supporting_citations.iter().all(|c| returned.contains(c.as_str())))
    }
}

/// Current UTC date in ISO YYYY-MM-DD form, computed without external crates.
pub fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    iso_from_unix(secs)
}

/// Current UTC timestamp in RFC3339 form (YYYY-MM-DDTHH:MM:SSZ).
pub fn now_rfc3339() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let date = iso_from_unix(secs);
    let day_secs = secs % 86400;
    format!("{date}T{:02}:{:02}:{:02}Z", day_secs / 3600, (day_secs % 3600) / 60, day_secs % 60)
}

/// Event-time validation for caller-supplied chronology: accepts RFC3339 UTC
/// (YYYY-MM-DDTHH:MM:SSZ) or a bare calendar date (YYYY-MM-DD). Both forms
/// compare lexicographically in the same ordering space, which is what the
/// brief's chronology relies on.
pub fn valid_occurred_at(s: &str) -> bool {
    if valid_calendar_date(s) {
        return true;
    }
    // YYYY-MM-DDTHH:MM:SSZ — strict shape plus real calendar date and
    // in-range clock fields.
    let b = s.as_bytes();
    if b.len() != 20 || b[10] != b'T' || b[19] != b'Z' {
        return false;
    }
    if !valid_calendar_date(&s[..10]) {
        return false;
    }
    let num = |i: usize| -> Option<u32> {
        let p = &b[i..i + 2];
        if p.iter().all(|c| c.is_ascii_digit()) {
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

pub fn iso_from_unix(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    // civil-from-days algorithm (Howard Hinnant)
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
    format!("{:04}-{:02}-{:02}", y, m, d)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceInfo {
    pub article_id: String,
    pub title: String,
    pub publisher: String,
    pub url: String,
    pub revision_url: String,
    pub license: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CitationOpen {
    pub citation: String,
    pub passage_id: String,
    pub revision: String,
    pub article_id: String,
    pub section: String,
    pub text: String,
    pub source: SourceInfo,
    /// True when the revision is superseded in the current view: the citation
    /// resolves as immutable historical evidence, not current authority.
    #[serde(default)]
    pub superseded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}

/// Real calendar-date validation for lifecycle windows. Effective windows are
/// lexicographically compared strings, so a malformed date silently becomes
/// never-visible, always-visible, or incorrectly ordered depending on shape —
/// shape-checking alone is insufficient because 2026-02-31 satisfies every
/// broad range yet never occurs. Owner API and import enforce this identically.
pub fn valid_calendar_date(s: &str) -> bool {
    let b = s.as_bytes();
    if s.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    if !s.bytes().all(|c| c.is_ascii_digit() || c == b'-') {
        return false;
    }
    let year: u32 = match s[0..4].parse() {
        Ok(y) => y,
        Err(_) => return false,
    };
    let month: u32 = match s[5..7].parse() {
        Ok(m) => m,
        Err(_) => return false,
    };
    let day: u32 = match s[8..10].parse() {
        Ok(d) => d,
        Err(_) => return false,
    };
    if !(1..=12).contains(&month) || year == 0 {
        return false;
    }
    let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let dim = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=dim).contains(&day)
}
