//! Durable Tier-2 entities and facts: project-scoped entity resolution,
//! byte-span-grounded belief records, deterministic belief revision and
//! fail-closed visibility derived from immutable Tier-1 passage support.
//!
//! The tables in this module are durable application state, not derived
//! retrieval state. `rebuild_index` may rebuild `facts_fts` and fill missing
//! embeddings, but it must never delete or rewrite the canonical rows here.

use crate::store::StoreError;

pub mod edges;
pub mod explain;
pub mod pack;
pub mod feedback;
pub(crate) mod ground;
pub mod lifecycle;
pub mod profile;
pub mod query;
pub mod alerts;
pub mod aggregate;
pub mod truth;
pub mod graph_read;
pub(crate) mod timeline;
pub mod cache;
pub mod index;
pub mod write;
pub mod verbs;
#[cfg(test)]
mod tests;

pub use lifecycle::*;
pub use query::*;
pub use write::*;

/// SHA-256 truncation used for write-time span grounding. Twenty-four hex
/// chars ( twelve bytes ) matches the citation-token truncation discipline:
/// enough collision resistance for immutable local evidence while staying
/// compact in receipts and tests.
pub const SPAN_DIGEST_HEX_LEN: usize = 24;

pub fn sha256_span_prefix(bytes: &[u8]) -> String {
    crate::citation::sha256_hex(bytes)[..SPAN_DIGEST_HEX_LEN].to_string()
}

pub(crate) fn invalid_fact(detail: impl Into<String>) -> StoreError {
    StoreError::InvalidFact { detail: detail.into() }
}

/// Not-found-or-ineligible fact error: oracle-free absence, typed at
/// construction so HTTP adaptation never inspects message strings.
pub(crate) fn invalid_fact_notfound(detail: impl Into<String>) -> StoreError {
    StoreError::FactNotFoundOrIneligible { detail: detail.into() }
}

/// Idempotency-conflict fact error: a replayed key carrying a different
/// payload than the recorded write.
pub(crate) fn invalid_fact_conflict(detail: impl Into<String>) -> StoreError {
    StoreError::FactIdempotencyConflict { detail: detail.into() }
}

/// Normalize entity names and aliases for project-local lookup. The stored
/// canonical display name keeps its original casing; this normalized form is
/// only an identity key, so punctuation-insensitive search never mutates the
/// owner-visible entity label.
pub fn normalize_entity_key(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

/// Normalize object text for zero-LLM duplicate folding. This deliberately
/// does not stem or semanticize: exact textual equivalence is fully
/// deterministic, and embeddings are the separate optional fuzzy arm.
pub fn normalize_object_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

/// Canonical object identity for dedup/conflict decisions across write,
/// timeline, profile and query code. A resolved entity ID is always a
/// stronger identity than display text: two distinct entities that happen to
/// share a name (`Paris, France` versus `Paris, Texas`) must never collapse
/// into one memory. Unresolved rows fall back to normalized lexical identity,
/// and only the write path may enrich unresolved rows into resolved ones.
pub(crate) fn object_identity_key(object_entity_id: Option<&str>, object_text: &str) -> String {
    // T3 precedence: a resolved entity wins; otherwise a measurement-shaped
    // object carries its exact canonical measurement identity (so "1 mW"
    // and "1 MW" are NEVER the same fact while "1.0 mW" and "1 mW" are);
    // everything else falls back to the normalized literal.
    match object_entity_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => format!("ent:{id}"),
        None => match aggregate::canonical_measurement_identity(object_text) {
            Some(mk) => format!("meas:{mk}"),
            None => format!("lit:{}", normalize_object_text(object_text)),
        },
    }
}

/// Default episodic/membership/state semantics when the write omits the
/// field. Singletons are state slots; multi rows default to durable
/// memberships. Extraction assigns "episode" explicitly for episodic event
/// predicates.
pub(crate) fn default_fact_semantics(slot_cardinality: &str) -> &'static str {
    if slot_cardinality == "single" {
        truth::FactSemantics::State.as_str()
    } else {
        truth::FactSemantics::Membership.as_str()
    }
}

/// Normalize an incoming write's fact_semantics value. Invalid explicit
/// values are rejected at the write boundary; this function only maps the
/// omitted empty input onto the cardinality default so the durable row is
/// always explicit. Write-path only — readers consume the canonical stored
/// value directly.
pub(crate) fn normalize_fact_semantics<'a>(value: &'a str, slot_cardinality: &str) -> &'a str {
    if value.is_empty() {
        default_fact_semantics(slot_cardinality)
    } else {
        value
    }
}

/// One immutable Tier-1 byte-span anchor. No quote text is stored here or in
/// the database row it becomes: offsets plus the digest are sufficient to
/// verify grounding at write time and disappear cleanly under retention.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct FactSupportInput {
    pub passage_id: String,
    pub span_start: usize,
    pub span_end: usize,
    pub span_digest: String,
}

/// Typed fact write accepted by the core and forwarded verbatim by REST.
/// Entity names resolve inside `project` only; `claim_slot` is always derived
/// server-side and is never caller-controlled.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FactWriteSpec {
    pub idempotency_key: String,
    pub project: String,
    #[serde(default)]
    pub scope: String,
    #[serde(alias = "subject_name")]
    pub subject: String,
    #[serde(default)]
    pub subject_aliases: Vec<String>,
    #[serde(default)]
    pub entity_kind: String,
    pub predicate: String,
    #[serde(alias = "object")]
    pub object_text: String,
    #[serde(default)]
    pub object_entity: Option<String>,
    #[serde(default)]
    pub object_entity_aliases: Vec<String>,
    #[serde(default = "default_slot_cardinality")]
    pub slot_cardinality: String,
    #[serde(default)]
    pub valid_from: Option<String>,
    #[serde(default)]
    pub authority: i64,
    #[serde(default = "default_extractor_id")]
    pub extractor_id: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Episodic/membership/state semantics. Empty means the pre-v6 write
    /// shape and normalizes to the cardinality default; explicit values must
    /// be one of state|membership|episode.
    #[serde(default)]
    pub fact_semantics: String,
    #[serde(default)]
    pub supports: Vec<FactSupportInput>,
    /// Explicit conjunctive support structure. Each inner vector is a jointly
    /// required conjunction (AND) and the outer vector a disjunction (OR):
    /// `(A AND B) OR (C AND D)`. Empty means the pre-M3.6-C write shape: every
    /// `supports` span independently corroborates the assertion (each forms
    /// its own single-span group). Spans listed in `supports` alongside
    /// non-empty `support_groups` keep that independent meaning and are added
    /// as their own single-span groups.
    #[serde(default)]
    pub support_groups: Vec<Vec<FactSupportInput>>,
}

fn default_slot_cardinality() -> String {
    "multi".to_string()
}
fn default_extractor_id() -> String {
    "manual".to_string()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FactWriteReceipt {
    /// inserted | merged | already_present
    pub status: String,
    pub fact_id: String,
    pub idempotency_key: String,
    pub subject_entity_id: String,
    pub object_entity_id: Option<String>,
    pub claim_slot: String,
}

/// Normalize a semantic concept tag for deterministic indexing. Tags are
/// lowercase snake_case, deduplicated in first-use order, and capped small so
/// write-time noise cannot swamp object/predicate semantics.
pub fn normalize_tags(tags: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in tags {
        let mut tag = String::new();
        let mut last_us = false;
        for c in raw.trim().chars() {
            if c.is_ascii_uppercase() && tag.chars().last().is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit()) {
                tag.push('_');
                last_us = false;
            }
            let c = c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() {
                tag.push(c); last_us = false;
            } else if !last_us && !tag.is_empty() {
                tag.push('_'); last_us = true;
            }
        }
        while tag.ends_with('_') { tag.pop(); }
        while tag.starts_with('_') { tag.remove(0); }
        if !tag.is_empty() && !out.contains(&tag) {
            out.push(tag);
        }
    }
    out.sort();
    out.truncate(8);
    out
}

pub(crate) fn tags_blob(tags: &[String]) -> String {
    normalize_tags(tags).join(",")
}

pub(crate) fn parse_tags(blob: &str) -> Vec<String> {
    blob.split(',').filter(|t| !t.is_empty()).map(str::to_string).collect()
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct FactHit {
    pub fact_id: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub slot_cardinality: String,
    pub valid_from: String,
    #[serde(default)]
    pub asserted_at: String,
    pub valid_until: Option<String>,
    pub status: String,
    pub staleness_tier: String,
    pub scope: String,
    pub claim_slot: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Citation tokens of the currently eligible Tier-1 support passages.
    /// They are tokens into the immutable verbatim ledger, never copied text.
    pub citations: Vec<String>,
}

/// One zero-LLM stale-premise interception: the query explicitly referenced
/// an outdated belief, and the alert pairs that superseded premise with its
/// citation-backed current replacement. Both sides carry only citation tokens
/// into the immutable ledger, never copied text. Alerts are emitted strictly
/// for facts backed by caller-eligible, non-revoked citations — private or
/// revoked premises never emit anything.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct StalePremiseAlert {
    pub superseded_fact_id: String,
    pub subject: String,
    pub predicate: String,
    pub superseded_object: String,
    pub superseded_valid_from: String,
    pub superseded_valid_until: Option<String>,
    pub superseded_citations: Vec<String>,
    pub current_fact_id: String,
    pub current_object: String,
    pub current_valid_from: String,
    pub current_citations: Vec<String>,
    /// superseded_premise | stale_dependency
    pub reason: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct FactSearchResponse {
    /// ok | insufficient_context | conflicting_evidence
    pub status: String,
    pub query: String,
    pub facts: Vec<FactHit>,
    pub effective_time: String,
    /// Deterministic stale-premise interceptions. Empty on ordinary queries,
    /// so existing API consumers see a wire-identical response.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_premise_alerts: Vec<StalePremiseAlert>,
    /// M4-C advisory structured aggregations over the query-matched surviving
    /// effective facts. Populated only when the request opted in with
    /// `include_aggregations`; omitted otherwise so default callers keep
    /// byte-identical wire responses. Always advisory — never a closed-world
    /// claim, never read-time inference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aggregations: Option<aggregate::AdvisoryAggregationReport>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StalenessPolicy {
    pub as_of: String,
    pub stale_after_days: u32,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ArchiveReport {
    pub status: String,
    pub as_of: String,
    pub stale_after_days: u32,
    pub scanned: usize,
    pub archived: usize,
}

/// One durable write-level assertion record: the immutable evidence atom
/// truth maintenance recomputes beliefs from. Unlike the mutable `facts` row
/// (whose valid-time interval is maintained as derived write-time state for
/// backward compatibility), an assertion is never rewritten: merging,
/// supersession and reconfirmation all preserve the incoming write's exact
/// temporal and provenance fields here.
#[derive(Debug, Clone)]
pub(crate) struct AssertionRow {
    pub assertion_id: String,
    pub fact_id: String,
    pub object_entity_id: Option<String>,
    pub valid_from: String,
    pub valid_from_epoch: i64,
    pub authority: i64,
    pub tags: Vec<String>,
    /// The exact object text this assertion's write asserted — immutable
    /// evidence atoms never rewrite it even when the fact row merges.
    pub object_text: String,
}

pub(crate) fn assertion_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AssertionRow> {
    Ok(AssertionRow {
        assertion_id: row.get(0)?,
        fact_id: row.get(1)?,
        object_entity_id: row.get(2)?,
        valid_from: row.get(3)?,
        valid_from_epoch: row.get(4)?,
        authority: row.get(5)?,
        tags: parse_tags(&row.get::<_, String>(6)?),
        object_text: row.get(7)?,
    })
}

pub(crate) const ASSERTION_COLUMNS: &str = "assertion_id, fact_id, object_entity_id, valid_from, valid_from_epoch, authority, tags, object_text";

/// Canonical fact row used internally by write, query and lifecycle code.
/// Keeping the projection in one place prevents SQL column drift without
/// exposing rusqlite outside the core crate.
#[derive(Debug, Clone)]
pub(crate) struct FactRow {
    pub fact_id: String,
    pub project: String,
    pub scope: String,
    pub subject_entity_id: String,
    pub predicate: String,
    pub object_text: String,
    pub object_entity_id: Option<String>,
    pub slot_cardinality: String,
    pub claim_slot: String,
    pub valid_from: String,
    pub valid_from_epoch: i64,
    pub valid_until: Option<String>,
    pub valid_until_epoch: Option<i64>,
    pub last_confirmed_at: String,
    pub authority: i64,
    pub status: String,
    pub supersedes_fact_id: Option<String>,
    pub staleness_tier: String,
    pub embedding: Option<Vec<u8>>,
    pub tags: Vec<String>,
    /// Raw stored fact_semantics ('' for pre-v6 rows). Use `fact_semantics()`
    /// for the cardinality-normalized effective value.
    pub fact_semantics: String,
}

impl FactRow {
    /// Durable semantics. Every v1 write canonicalizes the cardinality
    /// default into the stored row, so the field is always explicit.
    pub(crate) fn semantics(&self) -> &str {
        &self.fact_semantics
    }
}

pub(crate) fn fact_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FactRow> {
    Ok(FactRow {
        fact_id: row.get(0)?,
        project: row.get(1)?,
        scope: row.get(2)?,
        subject_entity_id: row.get(3)?,
        predicate: row.get(4)?,
        object_text: row.get(5)?,
        object_entity_id: row.get(6)?,
        slot_cardinality: row.get(7)?,
        claim_slot: row.get(8)?,
        valid_from: row.get(9)?,
        valid_from_epoch: row.get(10)?,
        valid_until: row.get(11)?,
        valid_until_epoch: row.get(12)?,
        last_confirmed_at: row.get(13)?,
        authority: row.get(14)?,
        status: row.get(15)?,
        supersedes_fact_id: row.get(16)?,
        staleness_tier: row.get(17)?,
        embedding: row.get(18)?,
        tags: parse_tags(&row.get::<_, String>(19)?),
        fact_semantics: row.get(20)?,
    })
}

/// Structured logical claim identity: the four columns that decide whether
/// two fact rows compete for the same truth slot. Identity MUST be derived
/// from these columns directly — never from the stored `claim_slot` string.
/// The historical pipe-joined encoding is not injective: ("city",
/// "travel|prod") and ("city|travel", "prod") concatenate to the same key,
/// so slot lookups keyed on the string collapsed two unrelated claims into
/// one timeline, falsely superseding one of them across write, search,
/// profile, explain, timeline, and alerts. The struct ordering derives are
/// required for deterministic slot iteration.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ClaimSlotKey {
    pub project: String,
    pub subject_entity_id: String,
    pub predicate: String,
    pub scope: String,
}

impl ClaimSlotKey {
    pub(crate) fn from_fact(fact: &FactRow) -> Self {
        ClaimSlotKey {
            project: fact.project.clone(),
            subject_entity_id: fact.subject_entity_id.clone(),
            predicate: fact.predicate.clone(),
            scope: fact.scope.clone(),
        }
    }

    /// Borrowed-key variant for hot paths: same identity, zero allocation.
    pub(crate) fn borrowed(fact: &FactRow) -> (&str, &str, &str, &str) {
        (fact.project.as_str(), fact.subject_entity_id.as_str(), fact.predicate.as_str(), fact.scope.as_str())
    }
}

/// Injective canonical encoding of a claim slot for the durable `claim_slot`
/// column and receipt fields: a JSON array string. Unlike delimiter
/// concatenation this is mathematically collision-free for arbitrary field
/// contents, because JSON string escaping is a bijection. The column remains
/// display/audit lineage only — every identity decision in the engine keys
/// on the underlying columns — but a canonical injective form keeps that
/// audit data honest for databases written after this change.
pub(crate) fn encode_claim_slot(project: &str, subject_entity_id: &str, predicate: &str, scope: &str) -> String {
    serde_json::to_string(&[project, subject_entity_id, predicate, scope]).expect("string array serialization is infallible")
}

pub(crate) const FACT_COLUMNS: &str = "fact_id, project, scope, subject_entity_id, predicate, object_text, object_entity_id, slot_cardinality, claim_slot, valid_from, valid_from_epoch, valid_until, valid_until_epoch, last_confirmed_at, authority, status, supersedes_fact_id, staleness_tier, embedding, tags, fact_semantics";

/// Parse the repository's two accepted ISO chronology forms (YYYY-MM-DD and
/// RFC3339 UTC) into Unix seconds. Bare dates mean midnight UTC, matching the
/// half-open valid-time intervals used by belief revision.
pub fn unix_seconds_from_iso(value: &str) -> Option<i64> {
    if !crate::types::valid_occurred_at(value) {
        return None;
    }
    let date = &value[..10];
    let year: i64 = date[0..4].parse().ok()?;
    let month: i64 = date[5..7].parse().ok()?;
    let day: i64 = date[8..10].parse().ok()?;
    let mut secs = crate::temporal::days_from_civil(year, month, day) * 86_400;
    if value.len() == 20 {
        let h: i64 = value[11..13].parse().ok()?;
        let m: i64 = value[14..16].parse().ok()?;
        let s: i64 = value[17..19].parse().ok()?;
        secs += h * 3600 + m * 60 + s;
    }
    Some(secs)
}

pub(crate) fn fact_id_for(project: &str, idempotency_key: &str) -> String {
    // FROZEN v1 wire/storage format salt — must remain byte-identical forever so
    // pre-rename databases and frozen evaluation keys stay valid.
    let input = format!("ganesh-fact-v1|{project}|{idempotency_key}");
    format!("fact-{}", &crate::citation::sha256_hex(input.as_bytes())[..24])
}

pub(crate) fn entity_id_for(project: &str, canonical_norm: &str) -> String {
    // FROZEN v1 wire/storage format salt — must remain byte-identical forever.
    let input = format!("ganesh-entity-v1|{project}|{canonical_norm}");
    format!("ent-{}", &crate::citation::sha256_hex(input.as_bytes())[..24])
}

pub(crate) fn encode_vector(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Aggregate durable fact rows by write-time cardinality and belief status.
/// Benchmarks surface these counts directly so ontology regressions that
/// conflict multi-valued facts are visible instead of being inferred from
/// accuracy loss.
pub fn cardinality_status_counts(store: &crate::store::Store) -> Result<(i64, i64, i64, i64), crate::store::StoreError> {
    let mut out = (0, 0, 0, 0);
    let mut stmt = store.conn.prepare("SELECT slot_cardinality, status, COUNT(*) FROM facts GROUP BY slot_cardinality, status")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?;
    for row in rows {
        let (cardinality, status, count) = row?;
        match (cardinality.as_str(), status.as_str()) {
            ("single", "active") => out.0 += count,
            ("single", "conflicted") => out.1 += count,
            ("multi", "active") => out.2 += count,
            ("multi", "conflicted") => out.3 += count,
            _ => {}
        }
    }
    Ok(out)
}
