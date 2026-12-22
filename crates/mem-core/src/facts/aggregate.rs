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
        "£" | "gbp" => "gbp".to_string(),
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
    // Attached currency symbol form: <$|€|£><number>, with one optional
    // leading minus BEFORE the symbol (`-$5`). The number after the symbol
    // is strictly unsigned, so double negatives and misplaced signs
    // (`--$5`, `-$-5`, `-$ -5`) are rejected structurally.
    let (negative, unsigned) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t),
    };
    for symbol in ["$", "€", "£"] {
        if let Some(rest) = unsigned.strip_prefix(symbol) {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.') {
                if let Some(v) = strict_number(rest) {
                    return Some((if negative { -v } else { v }, normalize_unit(symbol)));
                }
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
    pub project: String,
    pub subject_entity_id: String,
    pub subject: String,
    pub predicate: String,
    pub object_text: String,
    pub fact_semantics: String,
    pub status: String,
    pub valid_from: String,
    pub scope: String,
    pub slot_conflicted: bool,
    pub citations: Vec<String>,
}

/// Assemble the advisory report purely in memory from pre-display-cap
/// operand candidates — the query-matched surviving effective facts with
/// their caller-visible citations — plus the truth-resolution completeness.
/// Deterministic: groups sorted by (subject, predicate, fact_semantics,
/// project, scope_lane, subject_entity_id), operands chronological by
/// (valid_from, fact_id), caps applied after sorting so the emitted subset
/// is input-order independent.
///
/// Grouping follows the exact logical slot identity of `facts::query`:
/// (project, subject_entity_id, scope_lane, predicate, fact_semantics).
/// Unscoped reads separate scope lanes (cross-environment merging
/// prevention); scoped reads merge base and scoped override into one lane —
/// so two different people named "Alice", the same entity in two projects,
/// or the same entity in prod vs staging can NEVER sum into one group.
pub(crate) fn build_aggregation_report(
    mut candidates: Vec<OperandCandidate>,
    resolution_completeness: ResolutionCompleteness,
    read_scope: &str,
) -> AdvisoryAggregationReport {
    let resolution_incomplete = resolution_completeness != ResolutionCompleteness::Complete;
    // Exact deduplication by fact_id — one operand per surviving effective
    // fact no matter how many support passages ground it. Distinct dated
    // episodes are distinct facts and stay distinct operands.
    candidates.sort_by(|a, b| a.fact_id.cmp(&b.fact_id));
    candidates.dedup_by(|a, b| a.fact_id == b.fact_id);
    // Drop ungrounded rows — an operand without surviving eligible citations
    // can never enter the report — and defensively drop statuses that the
    // truth pass should already have excluded: aggregations must never
    // surface a retracted, superseded or unsupported row even if a future
    // caller forgets to filter upstream.
    candidates.retain(|c| !c.citations.is_empty() && !matches!(c.status.as_str(), "retracted" | "superseded" | "unsupported"));

    // Group by logical identity — same scope-lane rule as the slot identity
    // in facts::query: unscoped reads distinguish scope exactly, scoped
    // reads merge base + override into a single lane.
    type GroupKey = (String, String, String, String, String);
    let mut groups: std::collections::BTreeMap<GroupKey, Vec<OperandCandidate>> = std::collections::BTreeMap::new();
    for c in candidates {
        let scope_lane = if read_scope.is_empty() { c.scope.to_ascii_lowercase() } else { String::new() };
        groups
            .entry((c.project.clone(), c.subject_entity_id.clone(), scope_lane, c.predicate.clone(), c.fact_semantics.clone()))
            .or_default()
            .push(c);
    }

    // Deterministic emission order over the display-oriented key before the
    // group cap: input-order independent and stable across projects,
    // entities and scope lanes.
    type GroupEntry = (GroupKey, Vec<OperandCandidate>);
    let mut entries: Vec<GroupEntry> = groups.into_iter().collect();
    entries.sort_by(|a, b| {
        let key = |e: &GroupEntry| {
            let m = &e.1[0];
            (m.subject.clone(), m.predicate.clone(), m.fact_semantics.clone(), e.0.0.clone(), e.0.2.clone(), e.0.1.clone())
        };
        key(a).cmp(&key(b))
    });

    let mut out_groups = Vec::new();
    // Knowable before iteration: more distinct groups than the report cap.
    // Dropping an unrelated overflow group loses zero operands from the
    // retained groups, so it marks the REPORT truncated — never the intact
    // retained groups themselves.
    let groups_dropped = entries.len() > MAX_GROUPS;
    let mut any_operands_truncated = false;
    for (group_pos, ((project, subject_entity_id, scope_lane, predicate, semantics), mut members)) in entries.into_iter().enumerate() {
        if group_pos >= MAX_GROUPS {
            break;
        }
        members.sort_by(|a, b| a.valid_from.cmp(&b.valid_from).then(a.fact_id.cmp(&b.fact_id)));
        // Conflict and degradation accounting covers ALL members BEFORE the
        // operand cap: a conflicted or degraded row truncated away by the
        // cap still fails the group closed — truncation can never launder a
        // conflict into a clean numeric summary.
        let conflicts_present = members.iter().any(|c| c.status == "conflicted" || c.slot_conflicted);
        let degraded_present = members.iter().any(|c| matches!(c.status.as_str(), "stale_dependency" | "needs_recheck"));
        let operands_truncated = members.len() > MAX_OPERANDS_PER_GROUP;
        members.truncate(MAX_OPERANDS_PER_GROUP);
        any_operands_truncated |= operands_truncated;
        let truncated = operands_truncated || resolution_incomplete;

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
                    let sum: f64 = values.iter().sum();
                    if !sum.is_finite() {
                        // Never emit f64::INFINITY into JSON: finite operands
                        // can still overflow in sum, and an infinite advisory
                        // number is worse than no number at all.
                        caveats.push("numeric_overflow".to_string());
                        None
                    } else {
                        Some(NumericSummary {
                            unit,
                            count: values.len(),
                            sum,
                            min: values.iter().cloned().fold(f64::INFINITY, f64::min),
                            max: values.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
                        })
                    }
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
        let subject = members.first().map(|m| m.subject.clone()).unwrap_or_default();
        // Collision-free group identity: project + entity always, scope lane
        // whenever the unscoped read separates lanes.
        let group_key = if scope_lane.is_empty() {
            format!("{subject}|{predicate}|{semantics}|{project}|{subject_entity_id}")
        } else {
            format!("{subject}|{predicate}|{semantics}|{project}|{subject_entity_id}|{scope_lane}")
        };
        out_groups.push(AdvisoryAggregationGroup {
            group_key,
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
    let truncated = any_operands_truncated || groups_dropped || resolution_incomplete;
    let mut caveats = Vec::new();
    if groups_dropped {
        caveats.push(format!("groups_exceeded_{MAX_GROUPS}"));
    }
    if any_operands_truncated {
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
            project: "alpha".into(),
            subject_entity_id: "ent-alice".into(),
            subject: "Alice".into(),
            predicate: "trained_for".into(),
            object_text: object.into(),
            fact_semantics: "episode".into(),
            status: status.into(),
            valid_from: valid_from.into(),
            scope: String::new(),
            slot_conflicted: false,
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
            "",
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
            "",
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
            "",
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
            "",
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
            "",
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
            "",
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
            "",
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
            "",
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
        let report = build_aggregation_report(std::mem::take(&mut candidates), ResolutionCompleteness::Complete, "");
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
            "",
        );
        assert!(report.groups[0].numeric_summary.is_none());
        assert_eq!(report.resolution_completeness, "depth_exceeded");
        assert!(report.truncated);
    }

    #[test]
    fn negative_currency_parsing() {
        assert_eq!(parse_measurement("-$5"), Some((-5.0, "usd".to_string())));
        assert_eq!(parse_measurement("-€1.5"), Some((-1.5, "eur".to_string())));
        assert_eq!(parse_measurement("-£10"), Some((-10.0, "gbp".to_string())));
        assert_eq!(parse_measurement("--$5"), None, "double negative rejected");
        assert_eq!(parse_measurement("-$-5"), None, "sign after symbol rejected");
        assert_eq!(parse_measurement("-$ -5"), None, "whitespace-split sign rejected");
        assert_eq!(parse_measurement("-5 hours"), Some((-5.0, "hour".to_string())), "negative unit measurements unaffected");
    }

    #[test]
    fn numeric_sum_overflow_is_honest() {
        // Exponent notation is not a strict decimal measurement at all.
        assert_eq!(parse_measurement("1e308 hours"), None, "scientific notation rejected structurally");
        // True overflow: each operand is finite (f64::MAX prints as a
        // 309-digit integer, a strict decimal), yet their sum is infinite —
        // never emit f64::INFINITY into JSON.
        let big = format!("{} hours", f64::MAX);
        assert!(parse_measurement(&big).is_some(), "max finite measurement parses");
        let report = build_aggregation_report(
            vec![
                cand("f1", &big, "2025-03-01", "active", vec!["c1"]),
                cand("f2", &big, "2025-04-01", "active", vec!["c2"]),
            ],
            ResolutionCompleteness::Complete,
            "",
        );
        let g = &report.groups[0];
        assert!(g.numeric_summary.is_none(), "overflowing sum must never emit: {:?}", g.numeric_summary);
        assert!(g.caveats.iter().any(|c| c == "numeric_overflow"), "{:?}", g.caveats);
    }

    #[test]
    fn retracted_and_superseded_rows_defensively_dropped() {
        let report = build_aggregation_report(
            vec![
                cand("f1", "3 hours", "2025-03-01", "retracted", vec!["c1"]),
                cand("f2", "5 hours", "2025-03-02", "superseded", vec!["c2"]),
                cand("f3", "9 hours", "2025-03-03", "unsupported", vec!["c3"]),
                cand("f4", "1 hr", "2025-04-01", "active", vec!["c4"]),
            ],
            ResolutionCompleteness::Complete,
            "",
        );
        assert_eq!(report.groups[0].operand_count, 1, "only the active row survives");
        assert_eq!(report.groups[0].operands[0].fact_id, "f4");
    }

    #[test]
    fn conflicted_operand_truncated_away_still_fails_closed() {
        // 64 clean operands fill the cap; the 65th (latest date, truncated
        // away) is conflicted — conflicts_present must reflect it.
        let mut candidates: Vec<OperandCandidate> = (0..64)
            .map(|i| cand(&format!("f{i:03}"), "3 hours", &format!("2025-01-{:02}", (i % 28) + 1), "active", vec!["c"]))
            .collect();
        candidates.push(cand("f999-conflicted", "3 hours", "2025-12-31", "conflicted", vec!["c"]));
        let report = build_aggregation_report(candidates, ResolutionCompleteness::Complete, "");
        let g = &report.groups[0];
        assert_eq!(g.operand_count, 64);
        assert!(g.truncated, "operand cap hit");
        assert!(g.conflicts_present, "truncated-away conflicted mate still fails closed");
        assert!(g.caveats.iter().any(|c| c == "conflicts_present"), "{:?}", g.caveats);
        assert!(g.numeric_summary.is_none());

        // Same for degradation.
        let mut candidates: Vec<OperandCandidate> = (0..64)
            .map(|i| cand(&format!("f{i:03}"), "3 hours", &format!("2025-01-{:02}", (i % 28) + 1), "active", vec!["c"]))
            .collect();
        candidates.push(cand("f999-stale", "3 hours", "2025-12-31", "stale_dependency", vec!["c"]));
        let report = build_aggregation_report(candidates, ResolutionCompleteness::Complete, "");
        let g = &report.groups[0];
        assert!(g.degraded_present, "truncated-away stale mate still fails closed");
        assert!(g.caveats.iter().any(|c| c == "degraded_present"), "{:?}", g.caveats);
        assert!(g.numeric_summary.is_none());
    }

    #[test]
    fn slot_conflicted_fails_closed() {
        let mut conflicted = cand("f1", "3 hours", "2025-03-01", "active", vec!["c1"]);
        conflicted.slot_conflicted = true;
        let report = build_aggregation_report(
            vec![conflicted, cand("f2", "1.5 hrs", "2025-04-15", "active", vec!["c2"])],
            ResolutionCompleteness::Complete,
            "",
        );
        let g = &report.groups[0];
        assert!(g.conflicts_present, "slot conflict surfaces even on active rows");
        assert!(g.numeric_summary.is_none(), "slot conflict suppresses numeric summary");
        assert_eq!(g.completeness, "partial");
        assert!(g.caveats.iter().any(|c| c == "conflicts_present"));
    }

    #[test]
    fn nine_groups_drop_marks_report_only() {
        // Nine distinct slots (distinct entities) compete for 8 group slots:
        // the report is truncated, the intact retained groups are not.
        let mut candidates = Vec::new();
        for i in 0..9 {
            let mut a = cand(&format!("f{i}a"), "3 hours", "2025-03-01", "active", vec!["c"]);
            a.subject_entity_id = format!("ent-{i}");
            a.subject = format!("Person{i}");
            let mut b = cand(&format!("f{i}b"), "1.5 hrs", "2025-04-01", "active", vec!["c"]);
            b.subject_entity_id = format!("ent-{i}");
            b.subject = format!("Person{i}");
            candidates.push(a);
            candidates.push(b);
        }
        let report = build_aggregation_report(candidates, ResolutionCompleteness::Complete, "");
        assert_eq!(report.groups.len(), 8, "capped at MAX_GROUPS");
        assert!(report.truncated, "report honest about the dropped 9th group");
        assert!(report.caveats.iter().any(|c| c == "groups_exceeded_8"), "{:?}", report.caveats);
        for g in &report.groups {
            assert!(!g.truncated, "intact retained group is not falsely truncated: {}", g.group_key);
            assert_eq!(g.completeness, "complete_within_known_memory");
            assert!(g.numeric_summary.is_some(), "intact 2-operand same-unit group keeps its summary: {}", g.group_key);
        }
    }

    #[test]
    fn cross_entity_project_and_scope_never_merge() {
        // Two distinct entities both named Alice, same project: two groups.
        let mut foreign_entity = cand("f2", "5 hours", "2025-03-01", "active", vec!["c2"]);
        foreign_entity.subject_entity_id = "ent-other-alice".into();
        let report = build_aggregation_report(
            vec![cand("f1", "3 hours", "2025-03-01", "active", vec!["c1"]), foreign_entity],
            ResolutionCompleteness::Complete,
            "",
        );
        assert_eq!(report.groups.len(), 2, "distinct entities never merge");
        assert_ne!(report.groups[0].group_key, report.groups[1].group_key);
        assert!(report.groups.iter().all(|g| g.operand_count == 1));

        // Same entity, two projects: two groups.
        let mut other_project = cand("f2", "5 hours", "2025-03-01", "active", vec!["c2"]);
        other_project.project = "public".into();
        let report = build_aggregation_report(
            vec![cand("f1", "3 hours", "2025-03-01", "active", vec!["c1"]), other_project],
            ResolutionCompleteness::Complete,
            "",
        );
        assert_eq!(report.groups.len(), 2, "cross-project never merges");
        assert!(report.groups.iter().all(|g| g.operand_count == 1));

        // Same entity+project, prod vs staging scope on an UNSCOPED read:
        // two separate lanes — never summed across environments.
        let mut staging = cand("f2", "5 hours", "2025-03-01", "active", vec!["c2"]);
        staging.scope = "staging".into();
        let mut prod = cand("f1", "3 hours", "2025-03-01", "active", vec!["c1"]);
        prod.scope = "prod".into();
        prod.predicate = "training_duration".into();
        staging.predicate = "training_duration".into();
        let report = build_aggregation_report(vec![prod, staging], ResolutionCompleteness::Complete, "");
        assert_eq!(report.groups.len(), 2, "unscoped read separates environments");
        assert!(report.groups.iter().all(|g| g.operand_count == 1), "never summed to 8 hours");
        assert!(report.groups.iter().any(|g| g.group_key.ends_with("|prod")));
        assert!(report.groups.iter().any(|g| g.group_key.ends_with("|staging")));

        // The same pair on a SCOPED read merges into one lane (base +
        // override semantics) — matching facts::query slot identity exactly.
        let mut staging = cand("f2", "5 hours", "2025-03-01", "active", vec!["c2"]);
        staging.scope = "staging".into();
        staging.predicate = "training_duration".into();
        let mut prod = cand("f1", "3 hours", "2025-03-01", "active", vec!["c1"]);
        prod.scope = "prod".into();
        prod.predicate = "training_duration".into();
        let report = build_aggregation_report(vec![prod, staging], ResolutionCompleteness::Complete, "prod");
        assert_eq!(report.groups.len(), 1, "scoped read merges lanes like slot identity");
    }

    #[test]
    fn ungrounded_rows_never_enter() {
        let report = build_aggregation_report(
            vec![
                cand("f1", "3 hours", "2025-03-01", "active", vec![]),
                cand("f2", "1 hr", "2025-04-01", "active", vec!["c2"]),
            ],
            ResolutionCompleteness::Complete,
            "",
        );
        assert_eq!(report.groups[0].operand_count, 1, "citationless rows drop out");
        assert_eq!(report.groups[0].operands[0].fact_id, "f2");
    }
}
