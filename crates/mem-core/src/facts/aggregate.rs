//! M4-C advisory structured aggregations over durable facts.
//!
//! Assembly is strictly truth-native: operands are the ALREADY-RESOLVED,
//! caller-visible, surviving effective facts produced by the M3.6-C truth
//! pass inside `facts::query` — never raw `facts` table rows. The report is
//! advisory forever: it can describe what memory contains, with conflicts,
//! degradation, truncation and resolution incompleteness explicitly
//! fail-closed, but it never claims closed-world completeness outside stored
//! memory and never performs read-time inference.

use super::truth::ResolutionCompleteness;

/// One operand of an advisory aggregation group: a single surviving
/// effective fact with the citations of its currently eligible Tier-1
/// support passages. A fact backed by three supporting passages is ONE
/// operand carrying three citations — never a triple-counted operand.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AggregationOperand {
    pub fact_id: String,
    pub subject: String,
    pub predicate: String,
    pub object_text: String,
    pub fact_semantics: String,
    pub status: String,
    pub valid_from: String,
    pub scope: String,
    pub citations: Vec<String>,
}

/// Strictly typed numeric summary over same-unit measurement operands.
/// Emitted only when every operand parses cleanly, units agree exactly, and
/// no conflict, degradation or truncation is present.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NumericSummary {
    pub unit: String,
    pub count: usize,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
}

/// One `(subject, predicate, fact_semantics)` group of operands.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AdvisoryAggregationGroup {
    pub group_key: String,
    pub subject: String,
    pub predicate: String,
    pub fact_semantics: String,
    /// Always true: aggregations describe stored memory, never closed-world
    /// truth about the world.
    pub advisory: bool,
    pub operand_count: usize,
    pub truncated: bool,
    pub conflicts_present: bool,
    pub degraded_present: bool,
    /// "partial" whenever anything fail-closed fired; otherwise honestly
    /// scoped to known memory — never a closed-world claim.
    pub completeness: String,
    pub operands: Vec<AggregationOperand>,
    pub numeric_summary: Option<NumericSummary>,
    pub caveats: Vec<String>,
}

/// The advisory aggregation report attached to an opt-in fact search.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AdvisoryAggregationReport {
    /// Always true — the report is never an authoritative computation over
    /// the world, only a description of stored, caller-visible memory.
    pub advisory: bool,
    /// Observability of the underlying truth-resolution budget outcome:
    /// "complete" | "depth_exceeded" | "breadth_exceeded" | "non_convergent".
    pub resolution_completeness: String,
    pub groups: Vec<AdvisoryAggregationGroup>,
    pub total_operands: usize,
    pub truncated: bool,
    pub caveats: Vec<String>,
}

/// Maximum operands per group before deterministic truncation.
pub(crate) const MAX_OPERANDS_PER_GROUP: usize = 64;
/// Maximum groups per report before deterministic truncation.
pub(crate) const MAX_GROUPS: usize = 8;

fn resolution_completeness_label(c: ResolutionCompleteness) -> &'static str {
    match c {
        ResolutionCompleteness::Complete => "complete",
        ResolutionCompleteness::DepthExceeded => "depth_exceeded",
        ResolutionCompleteness::BreadthExceeded => "breadth_exceeded",
        ResolutionCompleteness::NonConvergent => "non_convergent",
    }
}

/// Normalize a measurement unit token: common singular/plural/abbreviation
/// pairs collapse to one canonical spelling; any other purely alphabetic
/// unit falls back to its exact lowercase form (unknown plurals are NOT
/// guessed — "widgets" and "widget" simply remain distinct unknown units).
fn normalize_unit(unit: &str) -> String {
    let u = unit.to_ascii_lowercase();
    match u.as_str() {
        "h" | "hr" | "hrs" | "hour" | "hours" => "hour".to_string(),
        "min" | "mins" | "minute" | "minutes" => "minute".to_string(),
        "s" | "sec" | "secs" | "second" | "seconds" => "second".to_string(),
        "km" | "kilometer" | "kilometers" => "km".to_string(),
        "mi" | "mile" | "miles" => "mile".to_string(),
        "m" | "meter" | "meters" => "meter".to_string(),
        "kg" | "kilogram" | "kilograms" => "kg".to_string(),
        "lb" | "lbs" | "pound" | "pounds" => "lb".to_string(),
        "$" | "usd" | "dollar" | "dollars" => "usd".to_string(),
        "€" | "eur" | "euro" | "euros" => "eur".to_string(),
        "£" | "gbp" | "pound sterling" => "gbp".to_string(),
        other => other.to_string(),
    }
}

/// Parse a strict finite numeric measurement: either `<number> <unit>` with
/// exactly one whitespace-separated alphabetic unit token, or a currency
/// symbol directly attached to the number (`$5`, `€1.5`, `£10`). Explicitly
/// rejects — by construction, never by special case — years (bare integers
/// are unitless), ISO dates (dashes are not numeric), version strings
/// (`v1.2.3` is not numeric; `1.2.3` is not a finite single-decimal number),
/// unitless bare numbers, and non-finite parses. Returns `(value, normalized
/// unit)`.
pub(crate) fn parse_measurement(text: &str) -> Option<(f64, String)> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    // Strict numeric token: optional sign, digits with at most one decimal
    // point, at least one digit — nothing else. This rejects scientific
    // notation, hex, "inf"/"nan" spellings, multiple dots and date dashes
    // structurally.
    fn strict_number(token: &str) -> Option<f64> {
        let body = token.strip_prefix('-').unwrap_or(token);
        if body.is_empty() || body.matches('.').count() > 1 {
            return None;
        }
        if !body.chars().all(|c| c.is_ascii_digit() || c == '.') || !body.chars().any(|c| c.is_ascii_digit()) {
            return None;
        }
        let v: f64 = token.parse().ok()?;
        if v.is_finite() { Some(v) } else { None }
    }
    // Attached currency symbol form: <$|€|£><number>.
    for symbol in ["$", "€", "£"] {
        if let Some(rest) = t.strip_prefix(symbol) {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '-') {
                let v = strict_number(rest)?;
                return Some((v, normalize_unit(symbol)));
            }
            return None;
        }
    }
    // `<number> <unit>` — exactly two whitespace-separated tokens, the unit
    // purely alphabetic. A bare number yields ONE token and is rejected by
    // the arity check; a trailing stray token yields more than two.
    let parts: Vec<&str> = t.split_whitespace().collect();
    if parts.len() != 2 {
        return None;
    }
    let v = strict_number(parts[0])?;
    let unit = parts[1];
    if unit.is_empty() || !unit.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some((v, normalize_unit(unit)))
}

/// One already-resolved operand candidate: everything assembly needs from
/// the truth pass, owned so no borrow of the ranking pipeline is required.
pub(crate) struct OperandCandidate {
    pub fact_id: String,
    pub subject: String,
    pub predicate: String,
    pub object_text: String,
    pub fact_semantics: String,
    pub status: String,
    pub valid_from: String,
    pub scope: String,
    pub citations: Vec<String>,
}

/// Assemble the advisory report purely in memory from pre-display-cap
/// operand candidates — the query-matched surviving effective facts with
/// their caller-visible citations — plus the truth-resolution completeness.
/// Deterministic: groups sorted by (subject, predicate, fact_semantics),
/// operands chronological by (valid_from, fact_id), caps applied after
/// sorting so the emitted subset is input-order independent.
pub(crate) fn build_aggregation_report(
    mut candidates: Vec<OperandCandidate>,
    resolution_completeness: ResolutionCompleteness,
) -> AdvisoryAggregationReport {
    let resolution_incomplete = resolution_completeness != ResolutionCompleteness::Complete;
    // Exact deduplication by fact_id — one operand per surviving effective
    // fact no matter how many support passages ground it. Distinct dated
    // episodes are distinct facts and stay distinct operands.
    candidates.sort_by(|a, b| a.fact_id.cmp(&b.fact_id));
    candidates.dedup_by(|a, b| a.fact_id == b.fact_id);
    // Drop ungrounded rows: an operand without surviving eligible citations
    // can never enter the report.
    candidates.retain(|c| !c.citations.is_empty());

    // Group by (subject, predicate, fact_semantics) with deterministic order.
    let mut groups: std::collections::BTreeMap<(String, String, String), Vec<OperandCandidate>> = std::collections::BTreeMap::new();
    for c in candidates {
        groups.entry((c.subject.clone(), c.predicate.clone(), c.fact_semantics.clone())).or_default().push(c);
    }

    let mut out_groups = Vec::new();
    // Knowable before iteration: more distinct slots than the report cap.
    // Spec-literal: every retained group is marked truncated as well, since
    // operands of the dropped slots can never contribute to any summary.
    let groups_dropped = groups.len() > MAX_GROUPS;
    for (group_pos, ((subject, predicate, semantics), mut members)) in groups.into_iter().enumerate() {
        if group_pos >= MAX_GROUPS {
            break;
        }
        members.sort_by(|a, b| a.valid_from.cmp(&b.valid_from).then(a.fact_id.cmp(&b.fact_id)));
        let operands_truncated = members.len() > MAX_OPERANDS_PER_GROUP;
        members.truncate(MAX_OPERANDS_PER_GROUP);
        let conflicts_present = members.iter().any(|c| c.status == "conflicted");
        let degraded_present = members.iter().any(|c| matches!(c.status.as_str(), "stale_dependency" | "needs_recheck"));
        let truncated = operands_truncated || groups_dropped || resolution_incomplete;

        let mut caveats: Vec<String> = Vec::new();
        if conflicts_present {
            caveats.push("conflicts_present".to_string());
        }
        if degraded_present {
            caveats.push("degraded_present".to_string());
        }
        if truncated {
            caveats.push("truncated".to_string());
        }

        // Strict typed numeric aggregation: fail-closed on any conflict,
        // degradation or truncation; otherwise every operand must parse
        // cleanly AND share exactly one normalized unit.
        let numeric_summary = if members.len() >= 2 && !conflicts_present && !degraded_present && !truncated {
            let parsed: Vec<Option<(f64, String)>> = members.iter().map(|c| parse_measurement(&c.object_text)).collect();
            if parsed.iter().any(|p| p.is_none()) {
                caveats.push("non_numeric_operands".to_string());
                None
            } else {
                let parsed: Vec<(f64, String)> = parsed.into_iter().map(|p| p.expect("checked")).collect();
                let unit = parsed[0].1.clone();
                if parsed.iter().any(|(_, u)| u != &unit) {
                    caveats.push("mixed_units".to_string());
                    None
                } else {
                    let values: Vec<f64> = parsed.iter().map(|(v, _)| *v).collect();
                    Some(NumericSummary {
                        unit,
                        count: values.len(),
                        sum: values.iter().sum(),
                        min: values.iter().cloned().fold(f64::INFINITY, f64::min),
                        max: values.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
                    })
                }
            }
        } else {
            None
        };

        let completeness = if truncated || conflicts_present || degraded_present || resolution_incomplete {
            "partial"
        } else {
            "complete_within_known_memory"
        };
        let operand_count = members.len();
        out_groups.push(AdvisoryAggregationGroup {
            group_key: format!("{subject}|{predicate}|{semantics}"),
            subject,
            predicate,
            fact_semantics: semantics,
            advisory: true,
            operand_count,
            truncated,
            conflicts_present,
            degraded_present,
            completeness: completeness.to_string(),
            operands: members
                .into_iter()
                .map(|c| AggregationOperand {
                    fact_id: c.fact_id,
                    subject: c.subject,
                    predicate: c.predicate,
                    object_text: c.object_text,
                    fact_semantics: c.fact_semantics,
                    status: c.status,
                    valid_from: c.valid_from,
                    scope: c.scope,
                    citations: c.citations,
                })
                .collect(),
            numeric_summary,
            caveats,
        });
    }

    let total_operands = out_groups.iter().map(|g| g.operand_count).sum();
    let any_group_truncated = out_groups.iter().any(|g| g.truncated);
    let truncated = any_group_truncated || groups_dropped || resolution_incomplete;
    let mut caveats = Vec::new();
    if groups_dropped {
        caveats.push(format!("groups_exceeded_{MAX_GROUPS}"));
    }
    if any_group_truncated {
        caveats.push("group_truncation".to_string());
    }
    if resolution_incomplete {
        caveats.push("resolution_incomplete".to_string());
    }
    AdvisoryAggregationReport {
        advisory: true,
        resolution_completeness: resolution_completeness_label(resolution_completeness).to_string(),
        groups: out_groups,
        total_operands,
        truncated,
        caveats,
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn cand(fact_id: &str, object: &str, valid_from: &str, status: &str, citations: Vec<&str>) -> OperandCandidate {
        OperandCandidate {
            fact_id: fact_id.into(),
            subject: "Alice".into(),
            predicate: "trained_for".into(),
            object_text: object.into(),
            fact_semantics: "episode".into(),
            status: status.into(),
            valid_from: valid_from.into(),
            scope: String::new(),
            citations: citations.into_iter().map(str::to_string).collect(),
        }
    }

    #[test]
    fn distinct_dated_episodes_stay_distinct_and_chronological() {
        let report = build_aggregation_report(
            vec![
                cand("f-apr", "3 hours", "2025-04-15", "active", vec!["c2"]),
                cand("f-mar", "1.5 hrs", "2025-03-01", "active", vec!["c1"]),
            ],
            ResolutionCompleteness::Complete,
        );
        assert_eq!(report.groups.len(), 1);
        let g = &report.groups[0];
        assert_eq!(g.operand_count, 2, "distinct dated episodes never merge");
        assert_eq!(g.operands[0].fact_id, "f-mar", "chronological order first");
        assert_eq!(g.operands[1].fact_id, "f-apr");
        assert_eq!(g.completeness, "complete_within_known_memory");
        assert!(g.advisory && report.advisory);
    }

    #[test]
    fn one_fact_many_supports_is_one_operand() {
        // In the real pipeline a fact backed by three supporting passages
        // arrives ONCE with all surviving eligible citations already merged
        // by belief resolution: exactly one operand, never triple-counted.
        let report = build_aggregation_report(
            vec![
                cand("f1", "3 hours", "2025-03-01", "active", vec!["c1", "c2", "c3"]),
                cand("f2", "1.5 hrs", "2025-04-01", "active", vec!["c4"]),
            ],
            ResolutionCompleteness::Complete,
        );
        let g = &report.groups[0];
        assert_eq!(g.operand_count, 2);
        let f1 = g.operands.iter().find(|o| o.fact_id == "f1").unwrap();
        assert_eq!(f1.citations.len(), 3, "all three supports ride the single operand");
        // Defensive exact dedup: a duplicated fact_id can never multiply-count.
        let dup = build_aggregation_report(
            vec![
                cand("f1", "3 hours", "2025-03-01", "active", vec!["c1"]),
                cand("f1", "3 hours", "2025-03-01", "active", vec!["c1"]),
                cand("f2", "1.5 hrs", "2025-04-01", "active", vec!["c4"]),
            ],
            ResolutionCompleteness::Complete,
        );
        assert_eq!(dup.groups[0].operand_count, 2, "same fact_id dedups exactly");
    }

    #[test]
    fn strict_measurement_parsing() {
        assert_eq!(parse_measurement("3 hours"), Some((3.0, "hour".to_string())));
        assert_eq!(parse_measurement("1.5 hrs"), Some((1.5, "hour".to_string())));
        assert_eq!(parse_measurement("42"), None, "unitless bare number rejected");
        assert_eq!(parse_measurement("2024"), None, "bare year rejected");
        assert_eq!(parse_measurement("2025"), None);
        assert_eq!(parse_measurement("v1.2.3"), None, "version string rejected");
        assert_eq!(parse_measurement("1.2.3"), None, "multi-dot version rejected");
        assert_eq!(parse_measurement("2025-03-10"), None, "ISO date rejected");
        assert_eq!(parse_measurement("$5"), Some((5.0, "usd".to_string())));
        assert_eq!(parse_measurement("€1.5"), Some((1.5, "eur".to_string())));
        assert_eq!(parse_measurement("5 dollars"), Some((5.0, "usd".to_string())));
        assert_eq!(parse_measurement("2 km"), Some((2.0, "km".to_string())));
        assert_eq!(parse_measurement("2 kilometers"), Some((2.0, "km".to_string())));
    }

    #[test]
    fn numeric_summary_same_unit_only() {
        let report = build_aggregation_report(
            vec![
                cand("f1", "3 hours", "2025-03-01", "active", vec!["c1"]),
                cand("f2", "1.5 hrs", "2025-04-15", "active", vec!["c2"]),
            ],
            ResolutionCompleteness::Complete,
        );
        let summary = report.groups[0].numeric_summary.clone().expect("same normalized unit summarizes");
        assert_eq!(summary.unit, "hour");
        assert_eq!(summary.count, 2);
        assert!((summary.sum - 4.5).abs() < 1e-9);
        assert!((summary.min - 1.5).abs() < 1e-9);
        assert!((summary.max - 3.0).abs() < 1e-9);

        // Mixed units: no summary, honest caveat.
        let report = build_aggregation_report(
            vec![
                cand("f1", "3 hours", "2025-03-01", "active", vec!["c1"]),
                cand("f2", "5 km", "2025-04-15", "active", vec!["c2"]),
            ],
            ResolutionCompleteness::Complete,
        );
        let g = &report.groups[0];
        assert!(g.numeric_summary.is_none());
        assert!(g.caveats.iter().any(|c| c == "mixed_units"), "{:?}", g.caveats);

        // Non-numeric operands: no summary, honest caveat.
        let report = build_aggregation_report(
            vec![
                cand("f1", "3 hours", "2025-03-01", "active", vec!["c1"]),
                cand("f2", "a lot", "2025-04-15", "active", vec!["c2"]),
            ],
            ResolutionCompleteness::Complete,
        );
        let g = &report.groups[0];
        assert!(g.numeric_summary.is_none());
        assert!(g.caveats.iter().any(|c| c == "non_numeric_operands"), "{:?}", g.caveats);
    }

    #[test]
    fn conflict_and_degradation_fail_closed() {
        let report = build_aggregation_report(
            vec![
                cand("f1", "3 hours", "2025-03-01", "conflicted", vec!["c1"]),
                cand("f2", "1.5 hrs", "2025-04-15", "active", vec!["c2"]),
            ],
            ResolutionCompleteness::Complete,
        );
        let g = &report.groups[0];
        assert!(g.conflicts_present);
        assert!(g.numeric_summary.is_none(), "conflict suppresses numeric summary");
        assert_eq!(g.completeness, "partial");
        assert_eq!(g.operand_count, 2, "citation-linked operands still returned");
        assert!(g.caveats.iter().any(|c| c == "conflicts_present"));

        let report = build_aggregation_report(
            vec![
                cand("f1", "3 hours", "2025-03-01", "stale_dependency", vec!["c1"]),
                cand("f2", "1.5 hrs", "2025-04-15", "active", vec!["c2"]),
            ],
            ResolutionCompleteness::Complete,
        );
        let g = &report.groups[0];
        assert!(g.degraded_present);
        assert!(g.numeric_summary.is_none());
        assert_eq!(g.completeness, "partial");
        assert!(g.caveats.iter().any(|c| c == "degraded_present"));
    }

    #[test]
    fn truncation_is_honest_and_fail_closed() {
        let mut candidates: Vec<OperandCandidate> = (0..70)
            .map(|i| cand(&format!("f{i:03}"), "3 hours", &format!("2025-03-{:02}", (i % 28) + 1), "active", vec!["c"]))
            .collect();
        // distinct valid_from keeps all 70 as distinct operands in one group
        let report = build_aggregation_report(std::mem::take(&mut candidates), ResolutionCompleteness::Complete);
        let g = &report.groups[0];
        assert_eq!(g.operand_count, 64, "capped deterministically");
        assert!(g.truncated);
        assert_eq!(g.completeness, "partial");
        assert!(g.numeric_summary.is_none(), "truncation suppresses numeric summary");
        assert!(g.caveats.iter().any(|c| c == "truncated"));
        // Chronological ordering survives truncation: first operand is the earliest date.
        assert!(g.operands[0].valid_from <= g.operands[1].valid_from);

        // Resolution incompleteness alone forces truncated/partial too.
        let report = build_aggregation_report(
            vec![cand("f1", "3 hours", "2025-03-01", "active", vec!["c1"]), cand("f2", "1 hr", "2025-04-01", "active", vec!["c2"])],
            ResolutionCompleteness::DepthExceeded,
        );
        assert!(report.groups[0].numeric_summary.is_none());
        assert_eq!(report.resolution_completeness, "depth_exceeded");
        assert!(report.truncated);
    }

    #[test]
    fn ungrounded_rows_never_enter() {
        let report = build_aggregation_report(
            vec![
                cand("f1", "3 hours", "2025-03-01", "active", vec![]),
                cand("f2", "1 hr", "2025-04-01", "active", vec!["c2"]),
            ],
            ResolutionCompleteness::Complete,
        );
        assert_eq!(report.groups[0].operand_count, 1, "citationless rows drop out");
        assert_eq!(report.groups[0].operands[0].fact_id, "f2");
    }
}
