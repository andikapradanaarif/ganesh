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

/// Strict typed citation validation of two already-fetched payloads.
/// Pure classification — no IO — so gate logic and unit tests share it.
pub(crate) fn validate_citation_pair(rest: &Value, mcp: &Value, token: &str) -> CitationCheck {
    let parse = |v: &Value| -> Option<ganesh_core::types::CitationOpen> {
        if v.get("status").is_some() {
            return None;
        }
        serde_json::from_value(v.clone()).ok()
    };
    let rest_open = parse(rest);
    let mcp_open = parse(mcp);
    if rest_open.is_none() || mcp_open.is_none() {
        return CitationCheck::TransportError;
    }
    let rest_open = rest_open.unwrap();
    let mcp_open = mcp_open.unwrap();
    let sound = |open: &ganesh_core::types::CitationOpen| {
        open.citation == token && !open.passage_id.is_empty() && !open.revision.is_empty() && !open.text.is_empty()
    };
    if sound(&rest_open)
        && sound(&mcp_open)
        && rest_open.passage_id == mcp_open.passage_id
        && rest_open.revision == mcp_open.revision
        && rest_open.text == mcp_open.text
    {
        CitationCheck::Verified
    } else {
        CitationCheck::InvalidItem
    }
}

/// Fetch one citation payload over REST with the caller's credential.
/// Self-contained so this module never back-depends on any single gate.
fn get_citation_json(url: &str, api_key: &str) -> Result<Value, String> {
    match ureq::get(url).set("X-Ganesh-Key", api_key).call() {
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
pub(crate) fn verify_citation_pair(rest: &str, api_key: &str, mcp: &mut Mcp, token: &str) -> CitationCheck {
    let rest_json = get_citation_json(&format!("{rest}/v1/citations/{token}"), api_key)
        .unwrap_or(serde_json::json!({"status":"rest_error"}));
    let mcp_json = mcp.open(token);
    validate_citation_pair(&rest_json, &mcp_json, token)
}

/// Citation tokens carried on one fact row: `None` when the row carries no
/// usable citation at all — a hard verification failure, since a surfaced
/// belief must always cite its evidence.
pub(crate) fn row_citation_tokens(row: &Value) -> Option<Vec<String>> {
    let tokens: Vec<String> = row["citations"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|t| t.as_str().map(str::to_string))
        .filter(|t| !t.is_empty())
        .collect();
    (!tokens.is_empty()).then_some(tokens)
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
    pub transport_errors: usize,
    seen_tokens: std::collections::HashSet<String>,
}

/// Explicit gate verdict of a verification report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerificationStatus {
    Pass,
    Fail,
    Incomplete,
}

impl VerificationReport {
    /// Record one verified reference outcome. Counts the reference and, for
    /// verified pairs, both per-adapter verification and the identity match;
    /// transport errors and content mismatches accumulate separately so the
    /// final verdict can never conflate them.
    pub(crate) fn record(&mut self, token: &str, check: CitationCheck) {
        self.citation_references += 1;
        if self.seen_tokens.insert(token.to_string()) {
            self.unique_citations += 1;
        }
        match check {
            CitationCheck::Verified => {
                self.rest_verified += 1;
                self.mcp_verified += 1;
                self.identity_matches += 1;
            }
            CitationCheck::InvalidItem => {
                self.invalid_items += 1;
            }
            CitationCheck::TransportError => {
                self.transport_errors += 1;
            }
        }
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
        } else if self.transport_errors > 0 {
            VerificationStatus::Incomplete
        } else {
            VerificationStatus::Pass
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report_with(checks: &[(&str, CitationCheck)]) -> VerificationReport {
        let mut r = VerificationReport::default();
        for (token, check) in checks {
            r.record(token, *check);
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
}
