//! Shared strict typed citation verification for every benchmark gate.
//!
//! One source of truth for REST+MCP `CitationOpen` validation: payloads are
//! deserialized as the typed struct — adapter error envelopes (which carry a
//! `status` key and none of the typed fields) never parse — identity fields
//! must be non-empty, the citation must echo the requested token, and both
//! adapters must agree byte-for-byte on passage, revision and text. Transport
//! and decode failures are classified distinctly from content mismatches, so
//! a flaky adapter can never be misread as either a passing or a failing
//! citation: it makes the report INCOMPLETE, never PASS and never a
//! content-FAIL.

use serde_json::Value;

use crate::mcpx::Mcp;

pub(crate) fn is_adapter_transport_error(value: &Value) -> bool {
    matches!(value["status"].as_str(), Some("mcp_error" | "mcp_decode_error" | "rest_error" | "error"))
}

/// Outcome of verifying one citation token through both adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CitationCheck {
    /// Both adapters returned sound, mutually identical typed payloads.
    Verified,
    /// At least one adapter returned decodable content that was wrong —
    /// mismatched token, empty identity fields or REST/MCP disagreement.
    InvalidItem,
    /// The verification itself could not complete: REST transport failure,
    /// adapter error envelope, or an undecodable payload.
    TransportError,
}

/// Per-adapter outcome of one citation open, accounting each adapter
/// independently so a healthy adapter is never blamed for its peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdapterOutcome {
    /// Payload decoded as a sound typed `CitationOpen` echoing the token.
    Valid,
    /// Payload decoded but was wrong — empty identity fields or a
    /// mismatched citation echo.
    InvalidContent,
    /// Fetch failure, adapter error envelope, or undecodable payload.
    TransportError,
}

/// Classify one adapter payload independently of its peer.
fn classify_adapter(v: &Value, token: &str) -> (AdapterOutcome, Option<mem_core::types::CitationOpen>) {
    if v.get("status").is_some() {
        return (AdapterOutcome::TransportError, None);
    }
    let Ok(open) = serde_json::from_value::<mem_core::types::CitationOpen>(v.clone()) else {
        return (AdapterOutcome::TransportError, None);
    };
    let sound = open.citation == token && !open.passage_id.is_empty() && !open.revision.is_empty() && !open.text.is_empty();
    if sound {
        (AdapterOutcome::Valid, Some(open))
    } else {
        (AdapterOutcome::InvalidContent, None)
    }
}

/// Independently accounted outcome of one citation token opened through
/// both adapters: each adapter's own verdict plus whether the two sound
/// payloads agree byte-for-byte on passage, revision and text.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CitationPairOutcome {
    pub rest: AdapterOutcome,
    pub mcp: AdapterOutcome,
    pub identity_matches: bool,
}

impl CitationPairOutcome {
    /// The collapsed three-way check of the pair: both adapters sound and
    /// agreeing is Verified; ANY content failure — including both-valid
    /// payloads that disagree — is InvalidItem; everything else is transport
    /// interference. Content failure always dominates transport interference
    /// because it is positive evidence about the engine.
    pub(crate) fn check(&self) -> CitationCheck {
        let both_valid = self.rest == AdapterOutcome::Valid && self.mcp == AdapterOutcome::Valid;
        if both_valid && self.identity_matches {
            CitationCheck::Verified
        } else if self.rest == AdapterOutcome::InvalidContent
            || self.mcp == AdapterOutcome::InvalidContent
            || (both_valid && !self.identity_matches)
        {
            CitationCheck::InvalidItem
        } else {
            CitationCheck::TransportError
        }
    }
}

/// Detailed strict validation of two already-fetched payloads, accounting
/// each adapter independently. Pure classification — no IO.
pub(crate) fn validate_citation_pair_detailed(rest: &Value, mcp: &Value, token: &str) -> CitationPairOutcome {
    let (rest_outcome, rest_open) = classify_adapter(rest, token);
    let (mcp_outcome, mcp_open) = classify_adapter(mcp, token);
    let identity_matches = match (rest_open, mcp_open) {
        (Some(r), Some(m)) => r.passage_id == m.passage_id && r.revision == m.revision && r.text == m.text,
        _ => false,
    };
    CitationPairOutcome { rest: rest_outcome, mcp: mcp_outcome, identity_matches }
}

/// Fetch one citation payload over REST with the caller's credential.
/// Self-contained so this module never back-depends on any single gate.
fn get_citation_json(url: &str, api_key: &str) -> Result<Value, String> {
    match ureq::get(url).set(mem_brand::AUTH_HEADER, api_key).call() {
        Ok(resp) => resp.into_json::<Value>().map_err(|e| format!("decode GET {url}: {e}")),
        Err(ureq::Error::Status(code, resp)) => Err(format!(
            "http {code} GET {url}: {}",
            resp.into_json::<Value>().ok().unwrap_or(serde_json::json!({}))
        )),
        Err(e) => Err(format!("transport GET {url}: {e}")),
    }
}

/// Fetch one citation through both adapters exactly once each and classify
/// the pair strictly. A REST transport failure synthesizes an error envelope,
/// which the pair validation then classifies as a transport error.
pub(crate) fn verify_citation_pair_detailed(rest: &str, api_key: &str, mcp: &mut Mcp, token: &str) -> CitationPairOutcome {
    let rest_json = get_citation_json(&format!("{rest}/v1/citations/{token}"), api_key)
        .unwrap_or(serde_json::json!({"status":"rest_error"}));
    let mcp_json = mcp.open(token);
    validate_citation_pair_detailed(&rest_json, &mcp_json, token)
}

/// Strict extraction of one citation array field: well-formed tokens are
/// kept in order, while non-string or empty-string entries count as invalid
/// references instead of disappearing silently — a partially malformed
/// citation array is positive evidence of engine failure.
#[derive(Debug, Default)]
pub(crate) struct CitationExtraction {
    pub tokens: Vec<String>,
    pub invalid_entries: usize,
}

/// Extract the tokens of one citation array field strictly. A missing,
/// non-array or empty array yields zero tokens — the caller decides whether
/// that means absent citations (a missing-citation failure) — while malformed
/// entries inside an array always surface in `invalid_entries`.
pub(crate) fn extract_citation_tokens(field: &Value) -> CitationExtraction {
    let mut out = CitationExtraction::default();
    let Some(entries) = field.as_array() else {
        return out;
    };
    for entry in entries {
        match entry.as_str() {
            Some(token) if !token.is_empty() => out.tokens.push(token.to_string()),
            _ => out.invalid_entries += 1,
        }
    }
    out
}

/// Shared accumulation report for citation verification across a gate run,
/// with explicit three-state semantics: `Pass` requires every reference
/// verified with zero transport interference, `Fail` means at least one
/// content mismatch, and `Incomplete` means transport or decode failures
/// prevented a verdict — a run can never reach PASS through a flaky adapter.
#[derive(Debug, Default, Clone)]
pub(crate) struct VerificationReport {
    pub evidence_items: usize,
    pub citation_references: usize,
    pub unique_citations: usize,
    pub rest_verified: usize,
    pub mcp_verified: usize,
    pub identity_matches: usize,
    pub invalid_items: usize,
    /// Citation-open transport/decode failures ONLY: a search or explain
    /// adapter failure never lands here — attribution is exact, so a flaky
    /// read adapter can never masquerade as broken citation evidence.
    pub citation_transport_errors: usize,
    /// References whose verification was transport-affected, counting each
    /// logical reference — including cache-reused ones. Physical adapter
    /// failures stay in `citation_transport_errors`; this count reflects
    /// how much of the emitted evidence surface they touched, so a single
    /// physical failure on a thrice-referenced token reads as exactly one
    /// physical error affecting three references.
    pub transport_affected_references: usize,
    /// Search/explain read-adapter transport/decode failures, recorded
    /// through `record_adapter_transport_error` — never citation opens.
    pub adapter_transport_errors: usize,
    /// Physical adapter opens performed: one per unique token actually
    /// fetched. Logical `citation_references` counts every emitted reference
    /// including cache-reused ones, so on valid runs references >= items
    /// while physical opens stay deduplicated per unique token.
    pub adapter_open_attempts: usize,
    seen_tokens: std::collections::HashSet<String>,
}

/// Explicit gate verdict of a verification report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerificationStatus {
    Pass,
    Fail,
    Incomplete,
}

/// Shared three-state gate verdict, identical across every benchmark gate:
/// any content failure is FAIL, transport-or-decode interference without
/// content failure is INCOMPLETE, and only a clean sweep PASSes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateVerdict {
    Pass,
    Fail,
    Incomplete,
}

impl GateVerdict {
    pub(crate) fn exit_code(self) -> i32 {
        match self {
            GateVerdict::Pass => 0,
            GateVerdict::Fail => 1,
            GateVerdict::Incomplete => 3,
        }
    }

    pub(crate) fn status_str(self) -> &'static str {
        match self {
            GateVerdict::Pass => "PASS",
            GateVerdict::Fail => "FAIL",
            GateVerdict::Incomplete => "INCOMPLETE",
        }
    }
}

/// The one shared verdict computation: `content_failed` covers every engine
/// or content regression the gate measured, while the verification status
/// contributes citation-content failures (Fail) and transport interference
/// (Incomplete) — content failure always dominates.
pub(crate) fn gate_verdict(content_failed: bool, verification: VerificationStatus) -> GateVerdict {
    if content_failed || verification == VerificationStatus::Fail {
        GateVerdict::Fail
    } else if verification == VerificationStatus::Incomplete {
        GateVerdict::Incomplete
    } else {
        GateVerdict::Pass
    }
}

impl VerificationReport {
    pub(crate) fn record_adapter_transport_error(&mut self) {
        self.adapter_transport_errors += 1;
    }

    /// Total transport interference across both channels: the gate verdict
    /// cares that the run was interfered with, the split counters care
    /// about WHERE.
    pub(crate) fn total_transport_errors(&self) -> usize {
        self.citation_transport_errors + self.adapter_transport_errors
    }

    /// Record one verified reference outcome. Counts the reference and, for
    /// verified pairs, both per-adapter verification and the identity match;
    /// transport errors and content mismatches accumulate separately so the
    /// final verdict can never conflate them.
    /// Shared per-reference accounting: every emitted reference counts,
    /// whether freshly opened or reused from cache.
    fn record_reference(&mut self, token: &str, outcome: CitationPairOutcome) {
        self.citation_references += 1;
        if self.seen_tokens.insert(token.to_string()) {
            self.unique_citations += 1;
        }
        if outcome.rest == AdapterOutcome::Valid {
            self.rest_verified += 1;
        }
        if outcome.mcp == AdapterOutcome::Valid {
            self.mcp_verified += 1;
        }
        if outcome.identity_matches {
            self.identity_matches += 1;
        }
        // Transport-affected references derive from the per-adapter
        // outcomes DIRECTLY, independent of the collapsed verdict: content
        // precedence dominates the verdict, but a reference whose open hit
        // a transport failure on either adapter was still affected by it.
        if outcome.rest == AdapterOutcome::TransportError || outcome.mcp == AdapterOutcome::TransportError {
            self.transport_affected_references += 1;
        }
        match outcome.check() {
            CitationCheck::Verified | CitationCheck::TransportError => {}
            CitationCheck::InvalidItem => {
                self.invalid_items += 1;
            }
        }
    }

    /// Record one freshly opened reference: physical adapter attempts plus
    /// the independently accounted per-adapter outcomes. Physical transport
    /// errors are counted HERE and only here — once per failing adapter per
    /// physical open — so a reused cache hit can never multiply them, and
    /// simultaneous REST+MCP failures remain distinguishable as two.
    pub(crate) fn record_outcome(&mut self, token: &str, outcome: CitationPairOutcome) {
        self.adapter_open_attempts += 2;
        if outcome.rest == AdapterOutcome::TransportError {
            self.citation_transport_errors += 1;
        }
        if outcome.mcp == AdapterOutcome::TransportError {
            self.citation_transport_errors += 1;
        }
        self.record_reference(token, outcome);
    }

    /// Record one logical reference served from the per-response cache of an
    /// already-performed open: counts the reference without new adapter
    /// attempts, so references reflect what rows actually emit while physical
    /// opens stay deduplicated per unique token.
    pub(crate) fn record_reference_reused(&mut self, token: &str, outcome: CitationPairOutcome) {
        self.record_reference(token, outcome);
    }


    /// Record one surfaced item that carries no usable citation at all.
    /// A belief or alert without evidence is positive proof of failure —
    /// never transport interference — so it lands in `invalid_items`.
    pub(crate) fn record_missing_citations(&mut self) {
        self.invalid_items += 1;
    }

    /// The three-state verdict: content mismatches FAIL even when transport
    /// errors also occurred (the mismatch is positive evidence of failure),
    /// transport errors without mismatches make the run INCOMPLETE, and only
    /// a clean sweep PASSes.
    pub(crate) fn status(&self) -> VerificationStatus {
        if self.invalid_items > 0 {
            VerificationStatus::Fail
        } else if self.total_transport_errors() > 0 || self.transport_affected_references > 0 {
            VerificationStatus::Incomplete
        } else {
            VerificationStatus::Pass
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome_for(check: CitationCheck) -> CitationPairOutcome {
        match check {
            CitationCheck::Verified => CitationPairOutcome { rest: AdapterOutcome::Valid, mcp: AdapterOutcome::Valid, identity_matches: true },
            CitationCheck::InvalidItem => CitationPairOutcome { rest: AdapterOutcome::Valid, mcp: AdapterOutcome::InvalidContent, identity_matches: false },
            CitationCheck::TransportError => CitationPairOutcome { rest: AdapterOutcome::TransportError, mcp: AdapterOutcome::TransportError, identity_matches: false },
        }
    }

    fn report_with(checks: &[(&str, CitationCheck)]) -> VerificationReport {
        let mut r = VerificationReport::default();
        for (token, check) in checks {
            r.record_outcome(token, outcome_for(*check));
        }
        r
    }

    #[test]
    fn clean_sweep_is_pass() {
        let r = report_with(&[("a", CitationCheck::Verified), ("b", CitationCheck::Verified), ("a", CitationCheck::Verified)]);
        assert_eq!(r.status(), VerificationStatus::Pass);
        assert_eq!(r.unique_citations, 2);
        assert_eq!(r.citation_references, 3);
        assert_eq!(r.rest_verified, 3);
        assert_eq!(r.mcp_verified, 3);
        assert_eq!(r.identity_matches, 3);
    }

    #[test]
    fn content_mismatch_is_fail() {
        let r = report_with(&[("a", CitationCheck::Verified), ("b", CitationCheck::InvalidItem)]);
        assert_eq!(r.status(), VerificationStatus::Fail);
    }

    #[test]
    fn transport_errors_without_mismatch_are_incomplete() {
        let r = report_with(&[("a", CitationCheck::Verified), ("b", CitationCheck::TransportError)]);
        assert_eq!(r.status(), VerificationStatus::Incomplete);
    }

    #[test]
    fn fail_takes_precedence_over_incomplete() {
        let r = report_with(&[("a", CitationCheck::InvalidItem), ("b", CitationCheck::TransportError)]);
        assert_eq!(r.status(), VerificationStatus::Fail);
    }

    #[test]
    fn missing_citations_force_fail() {
        let mut r = report_with(&[("a", CitationCheck::Verified)]);
        r.record_missing_citations();
        assert_eq!(r.status(), VerificationStatus::Fail);
        assert_eq!(r.invalid_items, 1);
    }

    #[test]
    fn one_physical_failure_reused_counts_once_physically_thrice_in_references() {
        // One physical MCP transport failure on a token referenced three
        // times: exactly ONE physical citation transport error, three
        // transport-affected references, two physical open attempts.
        let mut r = VerificationReport::default();
        let outcome = CitationPairOutcome { rest: AdapterOutcome::Valid, mcp: AdapterOutcome::TransportError, identity_matches: false };
        r.record_outcome("tok", outcome);
        r.record_reference_reused("tok", outcome);
        r.record_reference_reused("tok", outcome);
        assert_eq!(r.adapter_open_attempts, 2);
        assert_eq!(r.citation_transport_errors, 1, "exactly the one physical MCP failure");
        assert_eq!(r.transport_affected_references, 3, "every logical reference was affected");
        assert_eq!(r.citation_references, 3);
        assert_eq!(r.status(), VerificationStatus::Incomplete);
    }

    #[test]
    fn simultaneous_rest_and_mcp_failure_is_distinguishable_as_two() {
        let mut r = VerificationReport::default();
        let outcome = CitationPairOutcome { rest: AdapterOutcome::TransportError, mcp: AdapterOutcome::TransportError, identity_matches: false };
        r.record_outcome("tok", outcome);
        assert_eq!(r.citation_transport_errors, 2, "both adapters physically failed");
        assert_eq!(r.transport_affected_references, 1);
        assert_eq!(r.status(), VerificationStatus::Incomplete);
    }

    #[test]
    fn content_failure_dominates_simultaneous_transport_error() {
        let mut r = VerificationReport::default();
        let outcome = CitationPairOutcome { rest: AdapterOutcome::InvalidContent, mcp: AdapterOutcome::TransportError, identity_matches: false };
        r.record_outcome("tok", outcome);
        assert_eq!(r.invalid_items, 1);
        assert_eq!(r.citation_transport_errors, 1, "the MCP failure is still physical");
        assert_eq!(r.transport_affected_references, 1, "the reference WAS transport-affected on MCP even though content failure dominates the verdict");
        assert_eq!(r.status(), VerificationStatus::Fail);
    }
}
