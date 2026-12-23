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

/// One logical-identity group of operands — `(project, subject_entity_id,
/// scope_lane, predicate, fact_semantics)` under the read's scope-lane rule,
/// never merely the display triple.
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

/// Normalize a measurement unit token. Exact case-sensitive matches cover
/// the one/two-letter SI symbols and currency signs — case is load-bearing
/// there (`mW` vs `MW`, `Pa` vs `pA`, `MB` vs `Mb` are different physical
/// units and must never merge). Case-insensitive matching applies ONLY to
/// unambiguous multi-letter English word aliases. Every other alphabetic
/// unit preserves its exact original casing — unknown plurals are never
/// guessed and distinct casings never merge.
fn normalize_unit(unit: &str) -> String {
    // Exact case-sensitive SI symbols and currency signs.
    match unit {
        "h" => return "hour".to_string(),
        "s" => return "second".to_string(),
        "m" => return "meter".to_string(),
        "km" => return "km".to_string(),
        "kg" => return "kg".to_string(),
        "$" => return "usd".to_string(),
        "€" => return "eur".to_string(),
        "£" => return "gbp".to_string(),
        _ => {}
    }
    // Case-insensitive unambiguous multi-letter English aliases only.
    let lower = unit.to_ascii_lowercase();
    match lower.as_str() {
        "hr" | "hrs" | "hour" | "hours" => "hour".to_string(),
        "min" | "mins" | "minute" | "minutes" => "minute".to_string(),
        "sec" | "secs" | "second" | "seconds" => "second".to_string(),
        "kilometer" | "kilometers" => "km".to_string(),
        "mi" | "mile" | "miles" => "mile".to_string(),
        "meter" | "meters" => "meter".to_string(),
        "kilogram" | "kilograms" => "kg".to_string(),
        "lb" | "lbs" | "pound" | "pounds" => "lb".to_string(),
        "usd" | "dollar" | "dollars" => "usd".to_string(),
        "eur" | "euro" | "euros" => "eur".to_string(),
        "gbp" => "gbp".to_string(),
        _ => unit.to_string(),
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
/// Strict decimal structure shared by the f64 and exact-i128 paths: the
/// validated digit body (sign stripped, at most one decimal point, at least
/// one digit — nothing else). Rejects scientific notation, hex, inf/nan
/// spellings, multiple dots and date dashes structurally.
fn strict_unsigned_digits(token: &str) -> Option<&str> {
    // NEVER strips a sign: ASCII digits with at most one decimal point and
    // at least one digit — nothing else. A sign is handled exactly once by
    // the caller, so "-$-5", "$-5" and "--5 hours" are rejected
    // structurally instead of laundering a double negative.
    if token.is_empty() || token.matches('.').count() > 1 {
        return None;
    }
    if !token.chars().all(|c| c.is_ascii_digit() || c == '.') || !token.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(token)
}

/// The decomposed strict measurement: sign, digit body and normalized unit.
/// Shared by the f64 path (`parse_measurement`) and the exact fixed-point
/// accumulation path so the two can never disagree on what even IS a number.
fn measurement_parts(text: &str) -> Option<(bool, String, String)> {
    let t = text.trim();
    if t.is_empty() {
        return None;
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
            if strict_unsigned_digits(rest).is_some() {
                return Some((negative, rest.to_string(), normalize_unit(symbol)));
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
    let unit = parts[1];
    if unit.is_empty() || !unit.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    // At most one leading minus, stripped exactly once — what remains must
    // be strictly unsigned digits.
    let (negative, unsigned_body) = match parts[0].strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, parts[0]),
    };
    let body = strict_unsigned_digits(unsigned_body)?.to_string();
    Some((negative, body, normalize_unit(unit)))
}

pub(crate) fn parse_measurement(text: &str) -> Option<(f64, String)> {
    let (negative, body, unit) = measurement_parts(text)?;
    let signed = if negative { format!("-{body}") } else { body };
    let v: f64 = signed.parse().ok()?;
    if v.is_finite() { Some((v, unit)) } else { None }
}

/// Exact fixed-point decimal: `mantissa / 10^scale` with the sign folded
/// into the mantissa. i128 holds every decimal a strict f64 measurement can
/// carry in practice; anything wider fails closed as precision loss rather
/// than rounding silently.
#[derive(Debug, Clone, Copy)]
struct ExactDecimal {
    mantissa: i128,
    scale: u32,
}

fn parse_exact_decimal(negative: bool, body: &str) -> Option<ExactDecimal> {
    let (int_part, frac_part) = match body.split_once('.') {
        Some((i, f)) => (i, f),
        None => (body, ""),
    };
    // Insignificant trailing fractional zeros carry no information —
    // "1.0000000000000000" IS 1 — so they never inflate the scale.
    let frac_part = frac_part.trim_end_matches('0');
    let digits = format!("{int_part}{frac_part}");
    let mantissa: i128 = digits.parse().ok()?;
    Some(ExactDecimal {
        mantissa: if negative { -mantissa } else { mantissa },
        scale: frac_part.len() as u32,
    })
}

/// Canonical measurement identity key (T3): one exact, case-sensitive-unit
/// identity for every measurement-shaped object text, shared by write-time
/// duplicate detection, truth projection, timeline keys and aggregation.
/// `parse_exact_decimal` already yields the canonical value form — trailing
/// fractional zeros stripped, sign folded into the mantissa, i128 arithmetic
/// exact — so equal values ("1.0 mW" vs "1 mW", "$5" vs "5 USD") share one
/// identity while distinct units ("1 mW" vs "1 MW") NEVER do. Emitted as
/// `{mantissa}e-{scale}|{unit}` (or `{mantissa}|{unit}` at scale zero) with
/// signed zero normalized to `0`. When the digits overflow i128 the exact
/// digit string itself becomes the identity — a huge measurement in mW is
/// never the same fact as one in MW.
pub(crate) fn canonical_measurement_identity(text: &str) -> Option<String> {
    let (negative, body, unit) = measurement_parts(text)?;
    if let Some(d) = parse_exact_decimal(negative, &body) {
        if d.mantissa == 0 {
            // Signed zero carries no distinct identity.
            return Some(format!("0|{unit}"));
        }
        if d.scale == 0 {
            return Some(format!("{}|{unit}", d.mantissa));
        }
        return Some(format!("{}e-{}|{unit}", d.mantissa, d.scale));
    }
    // i128-overflow fallback: normalized sign + concatenated
    // trailing-zero-trimmed digits + unit. The digit string IS the exact
    // decimal value, and the unit stays case-sensitively distinct.
    let (int_part, frac_part) = match body.split_once('.') {
        Some((i, f)) => (i, f),
        None => (body.as_str(), ""),
    };
    let frac_trimmed = frac_part.trim_end_matches('0');
    let concatenated = format!("{int_part}{frac_trimmed}");
    let stripped = concatenated.trim_start_matches('0');
    let digits = if stripped.is_empty() { "0" } else { stripped };
    let nonzero = digits != "0";
    let sign = if negative && nonzero { "-" } else { "" };
    if frac_trimmed.is_empty() || !nonzero {
        Some(format!("{sign}{digits}|{unit}"))
    } else {
        Some(format!("{sign}{digits}e-{}|{unit}", frac_trimmed.len()))
    }
}

/// Exact fixed-point to f64 emission check (S7): reduce trailing zeros,
/// then require the mantissa exactly representable as an integer-valued
/// f64 (< 2^53) and the scaled division finite. Shared by sum, min AND max
/// so no emitted advisory number is ever silently rounded.
fn exact_decimal_to_f64(mut mantissa: i128, mut scale: u32) -> Option<f64> {
    while scale > 0 && mantissa % 10 == 0 {
        mantissa /= 10;
        scale -= 1;
    }
    if mantissa.unsigned_abs() >= (1u128 << 53) {
        return None;
    }
    // T7: the divisor itself can overflow to infinity (scale > 308), which
    // would silently collapse any nonzero mantissa to exactly 0.0 — a
    // misleading zero summary. Both that and a genuine subnormal underflow
    // to zero are precision loss, never a number.
    let divisor = 10f64.powi(scale as i32);
    if !divisor.is_finite() {
        return None;
    }
    let v = mantissa as f64 / divisor;
    if !v.is_finite() || (mantissa != 0 && v == 0.0) {
        return None;
    }
    Some(v)
}

/// Outcome of exact fixed-point accumulation: either exact f64-emittable
/// values or an honest precision-loss failure — never a silently rounded
/// total.
enum ExactOutcome {
    Exact { sum: f64, min: f64, max: f64 },
    PrecisionLoss,
}

/// Exact i128 fixed-point accumulation over strict-decimal measurement
/// operands (R4). Aligns every operand to the maximum fractional scale,
/// accumulates with checked arithmetic, and verifies the FINAL emitted
/// values are exactly representable in f64 — so cancellation across the
/// 2^53 boundary (2^53-1 + 2 - (2^53-2)) yields exactly 3.0 instead of the
/// rounded f64 accumulation 2.0, while a genuinely unrepresentable final
/// total fails closed instead of pretending precision.
fn exact_decimal_summary(parsed: &[(bool, String, String)]) -> ExactOutcome {
    let mut exacts = Vec::with_capacity(parsed.len());
    for (negative, body, _) in parsed {
        match parse_exact_decimal(*negative, body) {
            Some(d) => exacts.push(d),
            None => return ExactOutcome::PrecisionLoss,
        }
    }
    let max_scale = exacts.iter().map(|d| d.scale).max().unwrap_or(0);
    let mut aligned = Vec::with_capacity(exacts.len());
    for d in &exacts {
        let diff = max_scale - d.scale;
        let Some(pow) = 10i128.checked_pow(diff) else { return ExactOutcome::PrecisionLoss };
        let Some(m) = d.mantissa.checked_mul(pow) else { return ExactOutcome::PrecisionLoss };
        aligned.push(m);
    }
    let mut sum_i128: i128 = 0;
    for m in &aligned {
        let Some(s) = sum_i128.checked_add(*m) else { return ExactOutcome::PrecisionLoss };
        sum_i128 = s;
    }
    let min_i128 = *aligned.iter().min().expect("non-empty operands");
    let max_i128 = *aligned.iter().max().expect("non-empty operands");
    // f64 exactness of ALL THREE final emitted values through one shared
    // check (S7): an unrepresentable or non-finite sum, min OR max fails
    // the whole summary closed — a rounded max is as much a lie as a
    // rounded sum.
    let (Some(sum), Some(min), Some(max)) = (
        exact_decimal_to_f64(sum_i128, max_scale),
        exact_decimal_to_f64(min_i128, max_scale),
        exact_decimal_to_f64(max_i128, max_scale),
    ) else {
        return ExactOutcome::PrecisionLoss;
    };
    ExactOutcome::Exact { sum, min, max }
}

/// Exact-decimal equality with scale alignment: "1.5" IS "1.50". Overflow
/// in alignment means equality cannot be proven — treated as UNEQUAL so a
/// doubtful pair never merges.
fn exact_decimals_equal(a: ExactDecimal, b: ExactDecimal) -> bool {
    let scale = a.scale.max(b.scale);
    let align = |d: ExactDecimal| -> Option<i128> {
        10i128.checked_pow(scale - d.scale).and_then(|pow| d.mantissa.checked_mul(pow))
    };
    match (align(a), align(b)) {
        (Some(ma), Some(mb)) => ma == mb,
        _ => false,
    }
}

/// Measurement-sensitive identity rule for duplicate folding (S1): two
/// object texts DIFFER whenever one is a strict measurement and the other
/// is not, or when both are measurements whose normalized units or exact
/// numeric values disagree ("1 mW" is never "1 MW", "1 hour" never "2
/// hours"). Two non-measurements NEVER differ under this rule — ordinary
/// case-insensitive and paraphrase folding is preserved exactly.
pub(crate) fn measurement_identity_differs(a: &str, b: &str) -> bool {
    match (measurement_parts(a), measurement_parts(b)) {
        (Some((nega, bodya, unita)), Some((negb, bodyb, unitb))) => {
            if unita != unitb {
                return true;
            }
            match (parse_exact_decimal(nega, &bodya), parse_exact_decimal(negb, &bodyb)) {
                (Some(da), Some(db)) => !exact_decimals_equal(da, db),
                // Unparseable magnitude cannot prove equality — never merge.
                _ => true,
            }
        }
        (Some(_), None) | (None, Some(_)) => true,
        (None, None) => false,
    }
}

/// THE shared scope-lane rule for logical fact identity, used identically
/// by the slot-conflict identity in `facts::query` and the aggregation
/// grouping in this module: unscoped reads distinguish scope EXACTLY
/// (case-sensitive — `PROD` and `prod` are distinct environments, matching
/// truth resolution); scoped reads merge base belief and scoped override
/// into a single lane.
pub(crate) fn read_scope_lane<'a>(read_scope: &str, fact_scope: &'a str) -> &'a str {
    if read_scope.is_empty() { fact_scope } else { "" }
}

/// Borrowed logical group identity `(project, subject_entity_id,
/// scope_lane, predicate, fact_semantics)` — zero-allocation key shared by
/// the grouping map, the dense-overflow set and the degraded-group set.
pub(crate) type GroupKey<'a> = (&'a str, &'a str, &'a str, &'a str, &'a str);

/// Compute the borrowed logical group identity of one fact row under a
/// read scope. Pure borrowing — the lane either aliases the fact's scope
/// or is the empty static string.
pub(crate) fn group_key<'a>(project: &'a str, subject_entity_id: &'a str, read_scope: &str, fact_scope: &'a str, predicate: &'a str, semantics: &'a str) -> GroupKey<'a> {
    (project, subject_entity_id, read_scope_lane(read_scope, fact_scope), predicate, semantics)
}

/// One borrowed already-resolved operand: zero-copy view over the caller-
/// visible truth pass products inside `facts::query`. The hot pipeline —
/// dedup, grouping, sorting, capping, pre-cap conflict/degradation scans —
/// runs entirely over these references; owned `AggregationOperand` structs
/// are materialized only for the retained emitted rows (at most 512).
pub(crate) struct OperandRef<'a> {
    pub fact_id: &'a str,
    pub project: &'a str,
    pub subject_entity_id: &'a str,
    pub subject: &'a str,
    pub predicate: &'a str,
    pub object_text: &'a str,
    pub fact_semantics: &'a str,
    pub status: &'a str,
    pub valid_from: &'a str,
    pub scope: &'a str,
    pub slot_conflicted: bool,
    /// The surviving assertions backing this row disagree in measurement
    /// identity — a pre-fix legacy merge of physically different quantities
    /// onto one row. Aggregations over such rows fail closed.
    pub ambiguous_measurement: bool,
    pub citations: &'a [String],
}

/// Assemble the advisory report purely in memory from pre-display-cap
/// borrowed operands — the query-matched surviving effective facts with
/// their caller-visible citations — plus the truth-resolution completeness,
/// the dense-recall overflow groups and the component-local degraded groups.
///
/// Deterministic: groups sorted by (subject, predicate, fact_semantics,
/// project, scope_lane, subject_entity_id), operands chronological by
/// (valid_from, fact_id), caps applied after sorting so the emitted subset
/// is input-order independent. Degradation accounting is component-local:
/// an unrelated subgraph exhausting the resolution budget marks only the
/// groups its degraded rows actually belong to — healthy disconnected
/// groups stay complete with their numeric summaries intact.
pub(crate) fn build_aggregation_report<'a>(
    candidates: Vec<OperandRef<'a>>,
    resolution_completeness: ResolutionCompleteness,
    read_scope: &str,
    recall_overflow_groups: &std::collections::HashSet<GroupKey<'a>>,
    degraded_groups: &std::collections::HashSet<GroupKey<'a>>,
) -> AdvisoryAggregationReport {
    let resolution_incomplete = resolution_completeness != ResolutionCompleteness::Complete;
    // Exact deduplication by fact_id — one operand per surviving effective
    // fact no matter how many support passages ground it. Distinct dated
    // episodes are distinct facts and stay distinct operands.
    let mut candidates = candidates;
    candidates.sort_by(|a, b| a.fact_id.cmp(b.fact_id));
    candidates.dedup_by(|a, b| a.fact_id == b.fact_id);
    // Drop ungrounded rows — an operand without surviving eligible citations
    // can never enter the report — and defensively drop statuses that the
    // truth pass should already have excluded: aggregations must never
    // surface a retracted, superseded or unsupported row even if a future
    // caller forgets to filter upstream.
    candidates.retain(|c| !c.citations.is_empty() && !matches!(c.status, "retracted" | "superseded" | "unsupported"));

    // Group by logical identity — the exact same scope-lane rule as the
    // slot identity in facts::query.
    type Key<'x> = (&'x str, &'x str, &'x str, &'x str, &'x str);
    let mut groups: std::collections::BTreeMap<Key, Vec<OperandRef<'a>>> = std::collections::BTreeMap::new();
    for c in candidates {
        let lane = read_scope_lane(read_scope, c.scope);
        groups.entry((c.project, c.subject_entity_id, lane, c.predicate, c.fact_semantics)).or_default().push(c);
    }

    // Deterministic emission order over the display-oriented key before the
    // group cap — comparing borrowed &str tuples only, zero clones.
    type Entry<'x> = (Key<'x>, Vec<OperandRef<'x>>);
    let mut entries: Vec<Entry> = groups.into_iter().collect();
    entries.sort_by(|a, b| {
        let (ma, mb) = (&a.1[0], &b.1[0]);
        (ma.subject, ma.predicate, ma.fact_semantics, a.0.0, a.0.2, a.0.1)
            .cmp(&(mb.subject, mb.predicate, mb.fact_semantics, b.0.0, b.0.2, b.0.1))
    });

    let mut out_groups = Vec::new();
    // Knowable before iteration: more distinct groups than the report cap.
    // Dropping an unrelated overflow group loses zero operands from the
    // retained groups, so it marks the REPORT truncated — never the intact
    // retained groups themselves.
    let groups_dropped = entries.len() > MAX_GROUPS;
    let mut any_operands_truncated = false;
    let mut any_recall_truncated = false;
    for (group_pos, ((project, subject_entity_id, scope_lane, predicate, semantics), mut members)) in entries.into_iter().enumerate() {
        if group_pos >= MAX_GROUPS {
            break;
        }
        members.sort_by(|a, b| a.valid_from.cmp(b.valid_from).then(a.fact_id.cmp(b.fact_id)));
        // Conflict and degradation accounting covers ALL members BEFORE the
        // operand cap: a conflicted or degraded row truncated away by the
        // cap still fails the group closed — truncation can never launder a
        // conflict into a clean numeric summary.
        let members_conflicted = members.iter().any(|c| c.status == "conflicted" || c.slot_conflicted);
        let members_ambiguous = members.iter().any(|c| c.ambiguous_measurement);
        let members_degraded = members.iter().any(|c| matches!(c.status, "stale_dependency" | "needs_recheck"));
        // Component-local degradation: the group is degraded when any member
        // row is degraded OR the truth pass marked this logical group as
        // degraded through rows that did not match this query (a degrading
        // dependency chain touching the slot at all fails it closed).
        let identity: GroupKey = (project, subject_entity_id, scope_lane, predicate, semantics);
        let degraded_present = members_degraded || degraded_groups.contains(&identity);
        let conflicts_present = members_conflicted;
        // Dense-recall overflow: the lexical/entity/scored membership is
        // exact, but a same-group row visible ONLY in dense[24..] proves the
        // dense ranking cap cut inside this group — its operand set may be
        // incomplete, so the group fails closed.
        let recall_truncated = recall_overflow_groups.contains(&identity);
        let operands_truncated = members.len() > MAX_OPERANDS_PER_GROUP;
        members.truncate(MAX_OPERANDS_PER_GROUP);
        any_operands_truncated |= operands_truncated;
        any_recall_truncated |= recall_truncated;
        let truncated = operands_truncated || recall_truncated;

        let mut caveats: Vec<String> = Vec::new();
        if conflicts_present {
            caveats.push("conflicts_present".to_string());
        }
        if members_ambiguous {
            caveats.push("ambiguous_measurement".to_string());
        }
        if degraded_present {
            caveats.push("degraded_present".to_string());
        }
        if truncated {
            caveats.push("truncated".to_string());
        }
        if recall_truncated {
            caveats.push("recall_truncated".to_string());
        }

        // Strict typed numeric aggregation, restricted to additive episode
        // semantics: state quotas, balances, memberships and temperatures
        // are never blindly summed. Fail-closed on any conflict, degradation
        // or truncation; otherwise every operand must parse cleanly AND
        // share exactly one normalized unit.
        let numeric_summary = if members.len() >= 2 && !conflicts_present && !degraded_present && !truncated && !members_ambiguous {
            if semantics != "episode" {
                caveats.push("non_additive_semantics".to_string());
                None
            } else {
                let parsed: Vec<Option<(bool, String, String)>> = members.iter().map(|c| measurement_parts(c.object_text)).collect();
                if parsed.iter().any(|p| p.is_none()) {
                    caveats.push("non_numeric_operands".to_string());
                    None
                } else {
                    let parsed: Vec<(bool, String, String)> = parsed.into_iter().map(|p| p.expect("checked")).collect();
                    let unit = parsed[0].2.clone();
                    if parsed.iter().any(|(_, _, u)| u != &unit) {
                        caveats.push("mixed_units".to_string());
                        None
                    } else {
                        // f64 first ONLY to detect true overflow — finite
                        // operands can still sum to infinity, and an infinite
                        // advisory number must never reach JSON.
                        // measurement_parts already validated structure for
                        // every operand, so parse_measurement can only fail
                        // on a non-finite magnitude — which IS infinite for
                        // the overflow detection it feeds.
                        let values: Vec<f64> = members
                            .iter()
                            .map(|c| parse_measurement(c.object_text).map(|(v, _)| v).unwrap_or(f64::INFINITY))
                            .collect();
                        let f64_sum: f64 = values.iter().sum();
                        if !f64_sum.is_finite() {
                            caveats.push("numeric_overflow".to_string());
                            None
                        } else {
                            // R4 exact fixed-point accumulation: integer
                            // cancellation at the 2^53 boundary is exact in
                            // i128 (2^53-1 + 2 - (2^53-2) == 3, never the
                            // rounded f64 2.0); anything that overflows the
                            // exact path fails closed as precision loss.
                            match exact_decimal_summary(&parsed) {
                                ExactOutcome::Exact { sum, min, max } => Some(NumericSummary {
                                    unit,
                                    count: values.len(),
                                    sum,
                                    min,
                                    max,
                                }),
                                ExactOutcome::PrecisionLoss => {
                                    caveats.push("numeric_precision_loss".to_string());
                                    None
                                }
                            }
                        }
                    }
                }
            }
        } else {
            None
        };

        let completeness = if truncated || conflicts_present || degraded_present || members_ambiguous {
            "partial"
        } else {
            "complete_within_known_memory"
        };
        let operand_count = members.len();
        let subject = members.first().map(|m| m.subject).unwrap_or("");
        // Collision-free group identity: canonical JSON array serialization
        // matching facts::encode_claim_slot — pipe- or quote-bearing
        // components can never alias across groups.
        let group_key = serde_json::to_string(&[project, subject_entity_id, scope_lane, predicate, semantics]).expect("string array serialization is infallible");
        out_groups.push(AdvisoryAggregationGroup {
            group_key,
            subject: subject.to_string(),
            predicate: predicate.to_string(),
            fact_semantics: semantics.to_string(),
            advisory: true,
            operand_count,
            truncated,
            conflicts_present,
            degraded_present,
            completeness: completeness.to_string(),
            operands: members
                .into_iter()
                .map(|c| AggregationOperand {
                    fact_id: c.fact_id.to_string(),
                    subject: c.subject.to_string(),
                    predicate: c.predicate.to_string(),
                    object_text: c.object_text.to_string(),
                    fact_semantics: c.fact_semantics.to_string(),
                    status: c.status.to_string(),
                    valid_from: c.valid_from.to_string(),
                    scope: c.scope.to_string(),
                    citations: c.citations.to_vec(),
                })
                .collect(),
            numeric_summary,
            caveats,
        });
    }

    let total_operands = out_groups.iter().map(|g| g.operand_count).sum();
    let truncated = any_operands_truncated || any_recall_truncated || groups_dropped;
    let mut caveats = Vec::new();
    if groups_dropped {
        caveats.push(format!("groups_exceeded_{MAX_GROUPS}"));
    }
    if any_operands_truncated {
        caveats.push("group_truncation".to_string());
    }
    if any_recall_truncated {
        caveats.push("recall_truncated".to_string());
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

    struct Owned {
        fact_id: String,
        project: String,
        subject_entity_id: String,
        subject: String,
        predicate: String,
        object_text: String,
        fact_semantics: String,
        status: String,
        valid_from: String,
        scope: String,
        citations: Vec<String>,
    }

    fn mk(fact_id: &str, object: &str, valid_from: &str, status: &str, citations: Vec<&str>) -> Owned {
        Owned {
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
            citations: citations.into_iter().map(str::to_string).collect(),
        }
    }

    fn oref(o: &Owned) -> OperandRef<'_> {
        OperandRef {
            fact_id: &o.fact_id,
            project: &o.project,
            subject_entity_id: &o.subject_entity_id,
            subject: &o.subject,
            predicate: &o.predicate,
            object_text: &o.object_text,
            fact_semantics: &o.fact_semantics,
            status: &o.status,
            valid_from: &o.valid_from,
            scope: &o.scope,
            slot_conflicted: false,
            ambiguous_measurement: false,
            citations: &o.citations,
        }
    }

    fn report_of(owned: &[Owned]) -> AdvisoryAggregationReport {
        let refs: Vec<OperandRef> = owned.iter().map(oref).collect();
        let empty: std::collections::HashSet<GroupKey> = std::collections::HashSet::new();
        build_aggregation_report(refs, ResolutionCompleteness::Complete, "", &empty, &empty)
    }

    #[test]
    fn distinct_dated_episodes_stay_distinct_and_chronological() {
        let owned = [
            mk("f-apr", "3 hours", "2025-04-15", "active", vec!["c2"]),
            mk("f-mar", "1.5 hrs", "2025-03-01", "active", vec!["c1"]),
        ];
        let report = report_of(&owned);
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
        let owned = [
            mk("f1", "3 hours", "2025-03-01", "active", vec!["c1", "c2", "c3"]),
            mk("f2", "1.5 hrs", "2025-04-01", "active", vec!["c4"]),
        ];
        let report = report_of(&owned);
        let g = &report.groups[0];
        assert_eq!(g.operand_count, 2);
        let f1 = g.operands.iter().find(|o| o.fact_id == "f1").unwrap();
        assert_eq!(f1.citations.len(), 3, "all three supports ride the single operand");
        // Defensive exact dedup: a duplicated fact_id can never multiply-count.
        let owned = vec![
            mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "1.5 hrs", "2025-04-01", "active", vec!["c4"]),
        ];
        let dup = report_of(&owned);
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
        assert_eq!(parse_measurement("1e308 hours"), None, "scientific notation rejected structurally");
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
    fn case_sensitive_units_never_merge() {
        // Load-bearing case distinctions in SI units.
        for (a, b) in [("1 mW", "1 MW"), ("5 MB", "6 Mb"), ("10 mL", "10 ML"), ("5 Pa", "5 pA"), ("10 s", "10 S")] {
            let owned = [
                mk("f1", a, "2025-03-01", "active", vec!["c1"]),
                mk("f2", b, "2025-04-01", "active", vec!["c2"]),
            ];
            let report = report_of(&owned);
            let g = &report.groups[0];
            assert!(g.numeric_summary.is_none(), "{a} + {b} must never summarize");
            assert!(g.caveats.iter().any(|c| c == "mixed_units"), "{a} + {b}: {:?}", g.caveats);
        }
        // Valid word-alias and decimal-currency matches still summarize.
        let owned = [
            mk("f1", "3 HOURS", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "1.5 hrs", "2025-04-01", "active", vec!["c2"]),
        ];
        let summary = report_of(&owned).groups[0].numeric_summary.clone().expect("HOURS is an unambiguous word alias");
        assert_eq!(summary.unit, "hour");
        assert!((summary.sum - 4.5).abs() < 1e-9, "{summary:?}");
        let owned = [
            mk("f1", "$5.25", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "2.75 USD", "2025-04-01", "active", vec!["c2"]),
        ];
        let summary = report_of(&owned).groups[0].numeric_summary.clone().expect("usd alias merges with $");
        assert_eq!(summary.unit, "usd");
        assert!((summary.sum - 8.0).abs() < 1e-9, "{summary:?}");
    }

    #[test]
    fn integer_precision_loss_is_honest() {
        // 2^53 is exactly representable but 2^53 + 1 is not — the sum must
        // never pretend precision it does not have.
        let owned = [
            mk("f1", "9007199254740992 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "1 hour", "2025-04-01", "active", vec!["c2"]),
        ];
        let report = report_of(&owned);
        let g = &report.groups[0];
        assert!(g.numeric_summary.is_none(), "silently-rounded total must never emit");
        assert!(g.caveats.iter().any(|c| c == "numeric_precision_loss"), "{:?}", g.caveats);
    }

    #[test]
    fn exact_decimal_cancellation_across_precision_boundary() {
        // R4 exact reproduction: integer cancellation straddling the 2^53
        // boundary must yield the exact total — f64 accumulation rounds
        // (2^53-1 + 2 - (2^53-2)) to 2.0, exact i128 arithmetic yields 3.0.
        let owned = vec![
            mk("f1", "9007199254740991 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "2 hours", "2025-04-01", "active", vec!["c2"]),
            mk("f3", "-9007199254740990 hours", "2025-05-01", "active", vec!["c3"]),
        ];
        let report = report_of(&owned);
        let g = &report.groups[0];
        let summary = g.numeric_summary.clone().expect("exact cancellation summarizes: {g:?}");
        assert!((summary.sum - 3.0).abs() < 1e-12, "exact sum 3.0, never the rounded 2.0: {summary:?}");
        assert!((summary.min - (-9007199254740990.0)).abs() < 1e-3, "{summary:?}");
        assert!((summary.max - 9007199254740991.0).abs() < 1e-3, "{summary:?}");
        assert!(!g.caveats.iter().any(|c| c == "numeric_precision_loss"), "{:?}", g.caveats);

        // Decimal cancellation control: fractional scale alignment is exact.
        let owned = vec![
            mk("f1", "9007199254740990 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "0.25 hours", "2025-04-01", "active", vec!["c2"]),
            mk("f3", "-9007199254740990 hours", "2025-05-01", "active", vec!["c3"]),
        ];
        let summary = report_of(&owned).groups[0].numeric_summary.clone().expect("decimal cancellation summarizes");
        assert!((summary.sum - 0.25).abs() < 1e-12, "exact 0.25: {summary:?}");

        // Final precision-loss control: the final total 2^53+1 is genuinely
        // unrepresentable — fail closed, never emit the rounded value.
        let owned = vec![
            mk("f1", "9007199254740991 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "2 hours", "2025-04-01", "active", vec!["c2"]),
        ];
        let report = report_of(&owned);
        let g = &report.groups[0];
        assert!(g.numeric_summary.is_none(), "2^53+1 final total must never emit");
        assert!(g.caveats.iter().any(|c| c == "numeric_precision_loss"), "{:?}", g.caveats);
    }

    #[test]
    fn s7_trailing_zeros_and_uniform_emission_validation() {
        // Boundary-scale min/max fail closed identically to the sum: the
        // exact sum 1 is representable but max 2^53+1 is not — never emit
        // the rounded 9007199254740994.0.
        let owned = vec![
            mk("f1", "9007199254740993.0 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "-9007199254740992.0 hours", "2025-04-01", "active", vec!["c2"]),
        ];
        let report = report_of(&owned);
        let g = &report.groups[0];
        assert!(g.numeric_summary.is_none(), "unrepresentable max must never emit: {g:?}");
        assert!(g.caveats.iter().any(|c| c == "numeric_precision_loss"), "{:?}", g.caveats);

        // Insignificant trailing fractional zeros carry no information:
        // 1.0000000000000000 IS 1, sums exactly, zero caveats.
        let owned = vec![
            mk("f1", "1.0000000000000000 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "2 hours", "2025-04-01", "active", vec!["c2"]),
        ];
        let g = report_of(&owned).groups[0].clone();
        let summary = g.numeric_summary.clone().expect("trailing zeros never lose precision: {g:?}");
        assert!((summary.sum - 3.0).abs() < 1e-12, "{summary:?}");
        assert!((summary.min - 1.0).abs() < 1e-12, "{summary:?}");
        assert!((summary.max - 2.0).abs() < 1e-12, "{summary:?}");
        assert!(g.caveats.is_empty(), "zero caveats: {:?}", g.caveats);

        // R4 exact cancellation still exact.
        let owned = vec![
            mk("f1", "9007199254740991 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "2 hours", "2025-04-01", "active", vec!["c2"]),
            mk("f3", "-9007199254740990 hours", "2025-05-01", "active", vec!["c3"]),
        ];
        let summary = report_of(&owned).groups[0].numeric_summary.clone().expect("exact cancellation");
        assert!((summary.sum - 3.0).abs() < 1e-12, "{summary:?}");
    }

    #[test]
    fn s8_strict_unsigned_currency_digits() {
        assert_eq!(parse_measurement("$-5"), None, "sign after symbol rejected");
        assert_eq!(parse_measurement("-$-5"), None, "double negative rejected");
        assert_eq!(parse_measurement("--$5"), None, "double leading minus rejected");
        assert_eq!(parse_measurement("--5 hours"), None, "double minus on unit form rejected");
        assert_eq!(parse_measurement("-$5"), Some((-5.0, "usd".to_string())), "valid negative currency");

        // Aggregating malformed currency never yields a silent number:
        // the malformed operand is non-numeric, so the group fails closed.
        for bad in ["$-5", "-$-5"] {
            let owned = vec![
                mk("f1", bad, "2025-03-01", "active", vec!["c1"]),
                mk("f2", "$8", "2025-04-01", "active", vec!["c2"]),
            ];
            let report = report_of(&owned);
            let g = &report.groups[0];
            assert!(g.numeric_summary.is_none(), "{bad} never sums: {g:?}");
            assert!(g.caveats.iter().any(|c| c == "non_numeric_operands"), "{bad}: {:?}", g.caveats);
        }
        // Valid negative currency sums exactly.
        let owned = vec![
            mk("f1", "-$5", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "$8", "2025-04-01", "active", vec!["c2"]),
        ];
        let summary = report_of(&owned).groups[0].numeric_summary.clone().expect("valid currency sums");
        assert!((summary.sum - 3.0).abs() < 1e-12, "{summary:?}");
        assert_eq!(summary.unit, "usd");
    }

    #[test]
    fn numeric_sum_overflow_is_honest() {
        // Each operand is finite (f64::MAX prints as a 309-digit integer, a
        // strict decimal), yet their sum is infinite — never emit
        // f64::INFINITY into JSON.
        let big = format!("{} hours", f64::MAX);
        assert!(parse_measurement(&big).is_some(), "max finite measurement parses");
        let owned = [
            mk("f1", &big, "2025-03-01", "active", vec!["c1"]),
            mk("f2", &big, "2025-04-01", "active", vec!["c2"]),
        ];
        let report = report_of(&owned);
        let g = &report.groups[0];
        assert!(g.numeric_summary.is_none(), "overflowing sum must never emit: {:?}", g.numeric_summary);
        assert!(g.caveats.iter().any(|c| c == "numeric_overflow"), "{:?}", g.caveats);
    }

    #[test]
    fn non_additive_semantics_never_sum() {
        // Two multi-cardinality STATE measurements in the same scope: state
        // quotas/balances/temperatures are never blindly summed.
        let mut a = mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]);
        a.fact_semantics = "state".into();
        let mut b = mk("f2", "7 hours", "2025-04-01", "active", vec!["c2"]);
        b.fact_semantics = "state".into();
        let owned = vec![a, b];
        let report = report_of(&owned);
        let g = &report.groups[0];
        assert!(g.numeric_summary.is_none(), "state semantics never sum");
        assert!(g.caveats.iter().any(|c| c == "non_additive_semantics"), "{:?}", g.caveats);
        assert_eq!(g.completeness, "complete_within_known_memory", "non-additive is honest, not degraded");
    }

    #[test]
    fn numeric_summary_same_unit_only() {
        let owned = [
            mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "1.5 hrs", "2025-04-15", "active", vec!["c2"]),
        ];
        let summary = report_of(&owned).groups[0].numeric_summary.clone().expect("same normalized unit summarizes");
        assert_eq!(summary.unit, "hour");
        assert_eq!(summary.count, 2);
        assert!((summary.sum - 4.5).abs() < 1e-9);
        assert!((summary.min - 1.5).abs() < 1e-9);
        assert!((summary.max - 3.0).abs() < 1e-9);

        let owned = [
            mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "5 km", "2025-04-15", "active", vec!["c2"]),
        ];
        let g = &report_of(&owned).groups[0];
        assert!(g.numeric_summary.is_none());
        assert!(g.caveats.iter().any(|c| c == "mixed_units"), "{:?}", g.caveats);

        let owned = [
            mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "a lot", "2025-04-15", "active", vec!["c2"]),
        ];
        let g = &report_of(&owned).groups[0];
        assert!(g.numeric_summary.is_none());
        assert!(g.caveats.iter().any(|c| c == "non_numeric_operands"), "{:?}", g.caveats);
    }

    #[test]
    fn conflict_and_degradation_fail_closed() {
        let owned = [
            mk("f1", "3 hours", "2025-03-01", "conflicted", vec!["c1"]),
            mk("f2", "1.5 hrs", "2025-04-15", "active", vec!["c2"]),
        ];
        let g = &report_of(&owned).groups[0];
        assert!(g.conflicts_present);
        assert!(g.numeric_summary.is_none(), "conflict suppresses numeric summary");
        assert_eq!(g.completeness, "partial");
        assert_eq!(g.operand_count, 2, "citation-linked operands still returned");
        assert!(g.caveats.iter().any(|c| c == "conflicts_present"));

        let owned = [
            mk("f1", "3 hours", "2025-03-01", "stale_dependency", vec!["c1"]),
            mk("f2", "1.5 hrs", "2025-04-15", "active", vec!["c2"]),
        ];
        let g = &report_of(&owned).groups[0];
        assert!(g.degraded_present);
        assert!(g.numeric_summary.is_none());
        assert_eq!(g.completeness, "partial");
        assert!(g.caveats.iter().any(|c| c == "degraded_present"));
    }

    #[test]
    fn truncation_is_honest_and_fail_closed() {
        let mut owned: Vec<Owned> = (0..70)
            .map(|i| mk(&format!("f{i:03}"), "3 hours", &format!("2025-03-{:02}", (i % 28) + 1), "active", vec!["c"]))
            .collect();
        let report = report_of(std::mem::take(&mut owned).as_slice());
        let g = &report.groups[0];
        assert_eq!(g.operand_count, 64, "capped deterministically");
        assert!(g.truncated);
        assert_eq!(g.completeness, "partial");
        assert!(g.numeric_summary.is_none(), "truncation suppresses numeric summary");
        assert!(g.caveats.iter().any(|c| c == "truncated"));
        assert!(g.operands[0].valid_from <= g.operands[1].valid_from);
    }

    #[test]
    fn resolution_incomplete_marks_report_only_not_healthy_groups() {
        // F8: resolution budget exhaustion is component-local. A group with
        // no degraded members and no degraded-group marking stays complete
        // with its numeric summary even when the report is depth_exceeded.
        let owned = [
            mk("f1", "1 hour", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "2 hours", "2025-04-01", "active", vec!["c2"]),
        ];
        let refs: Vec<OperandRef> = owned.iter().map(oref).collect();
        let empty: std::collections::HashSet<GroupKey> = std::collections::HashSet::new();
        let report = build_aggregation_report(refs, ResolutionCompleteness::DepthExceeded, "", &empty, &empty);
        assert_eq!(report.resolution_completeness, "depth_exceeded");
        assert!(report.caveats.iter().any(|c| c == "resolution_incomplete"));
        let g = &report.groups[0];
        assert!(!g.truncated, "healthy disconnected group not falsely truncated");
        assert_eq!(g.completeness, "complete_within_known_memory");
        let summary = g.numeric_summary.clone().expect("healthy group keeps its summary");
        assert!((summary.sum - 3.0).abs() < 1e-9, "{summary:?}");

        // The same group marked degraded through the component-local set
        // fails closed even with zero degraded MEMBERS.
        let refs: Vec<OperandRef> = owned.iter().map(oref).collect();
        let mut degraded = std::collections::HashSet::new();
        degraded.insert(group_key("alpha", "ent-alice", "", "", "trained_for", "episode"));
        let report = build_aggregation_report(refs, ResolutionCompleteness::DepthExceeded, "", &empty, &degraded);
        let g = &report.groups[0];
        assert!(g.degraded_present);
        assert_eq!(g.completeness, "partial");
        assert!(g.numeric_summary.is_none());
        assert!(g.caveats.iter().any(|c| c == "degraded_present"));
    }

    #[test]
    fn dense_recall_overflow_fails_closed() {
        // A same-group row visible only in dense[24..] marks the group
        // recall_truncated: operand set potentially incomplete, no summary.
        let owned = [
            mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "1 hr", "2025-04-01", "active", vec!["c2"]),
        ];
        let refs: Vec<OperandRef> = owned.iter().map(oref).collect();
        let empty: std::collections::HashSet<GroupKey> = std::collections::HashSet::new();
        let mut overflow = std::collections::HashSet::new();
        overflow.insert(group_key("alpha", "ent-alice", "", "", "trained_for", "episode"));
        let report = build_aggregation_report(refs, ResolutionCompleteness::Complete, "", &overflow, &empty);
        let g = &report.groups[0];
        assert!(g.truncated, "recall overflow truncates the group");
        assert_eq!(g.completeness, "partial");
        assert!(g.numeric_summary.is_none());
        assert!(g.caveats.iter().any(|c| c == "recall_truncated"), "{:?}", g.caveats);
        assert!(report.truncated);
        assert!(report.caveats.iter().any(|c| c == "recall_truncated"), "{:?}", report.caveats);
    }

    #[test]
    fn conflicted_operand_truncated_away_still_fails_closed() {
        // 64 clean operands fill the cap; the 65th (latest date, truncated
        // away) is conflicted — conflicts_present must reflect it.
        let mut owned: Vec<Owned> = (0..64)
            .map(|i| mk(&format!("f{i:03}"), "3 hours", &format!("2025-01-{:02}", (i % 28) + 1), "active", vec!["c"]))
            .collect();
        owned.push(mk("f999-conflicted", "3 hours", "2025-12-31", "conflicted", vec!["c"]));
        let report = report_of(&owned);
        let g = &report.groups[0];
        assert_eq!(g.operand_count, 64);
        assert!(g.truncated, "operand cap hit");
        assert!(g.conflicts_present, "truncated-away conflicted mate still fails closed");
        assert!(g.caveats.iter().any(|c| c == "conflicts_present"), "{:?}", g.caveats);
        assert!(g.numeric_summary.is_none());

        let mut owned: Vec<Owned> = (0..64)
            .map(|i| mk(&format!("f{i:03}"), "3 hours", &format!("2025-01-{:02}", (i % 28) + 1), "active", vec!["c"]))
            .collect();
        owned.push(mk("f999-stale", "3 hours", "2025-12-31", "stale_dependency", vec!["c"]));
        let report = report_of(&owned);
        let g = &report.groups[0];
        assert!(g.degraded_present, "truncated-away stale mate still fails closed");
        assert!(g.caveats.iter().any(|c| c == "degraded_present"), "{:?}", g.caveats);
        assert!(g.numeric_summary.is_none());
    }

    #[test]
    fn slot_conflicted_fails_closed() {
        let conflicted = mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]);
        let owned2 = mk("f2", "1.5 hrs", "2025-04-15", "active", vec!["c2"]);
        let mut r1 = oref(&conflicted);
        r1.slot_conflicted = true;
        let refs = vec![r1, oref(&owned2)];
        let empty: std::collections::HashSet<GroupKey> = std::collections::HashSet::new();
        let report = build_aggregation_report(refs, ResolutionCompleteness::Complete, "", &empty, &empty);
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
        let mut owned = Vec::new();
        for i in 0..9 {
            let mut a = mk(&format!("f{i}a"), "3 hours", "2025-03-01", "active", vec!["c"]);
            a.subject_entity_id = format!("ent-{i}");
            a.subject = format!("Person{i}");
            let mut b = mk(&format!("f{i}b"), "1.5 hrs", "2025-04-01", "active", vec!["c"]);
            b.subject_entity_id = format!("ent-{i}");
            b.subject = format!("Person{i}");
            owned.push(a);
            owned.push(b);
        }
        let report = report_of(&owned);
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
    fn group_key_is_collision_free_json() {
        // Pipe-bearing components that would collide under naive joining.
        let mut a = mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]);
        a.predicate = "a|b".into();
        a.scope = "c".into();
        let mut b = mk("f2", "5 hours", "2025-03-01", "active", vec!["c2"]);
        b.predicate = "a".into();
        b.scope = "b|c".into();
        let owned = vec![a, b];
        let report = report_of(&owned);
        assert_eq!(report.groups.len(), 2, "distinct logical identities stay distinct groups");
        assert_ne!(report.groups[0].group_key, report.groups[1].group_key, "serialized keys strictly distinct");
        // Canonical JSON array form: parseable, exact round-trip components.
        for g in &report.groups {
            let parsed: Vec<String> = serde_json::from_str(&g.group_key).expect("group_key is canonical JSON");
            assert_eq!(parsed.len(), 5, "[project, entity, lane, predicate, semantics]");
        }
        let keys: Vec<Vec<String>> = report.groups.iter().map(|g| serde_json::from_str(&g.group_key).unwrap()).collect();
        let combos: Vec<(&str, &str)> = keys.iter().map(|k| (k[3].as_str(), k[2].as_str())).collect();
        assert!(combos.contains(&("a|b", "c")), "{combos:?}");
        assert!(combos.contains(&("a", "b|c")), "{combos:?}");
    }

    #[test]
    fn cross_entity_project_and_scope_never_merge() {
        // Two distinct entities both named Alice, same project: two groups.
        let mut foreign_entity = mk("f2", "5 hours", "2025-03-01", "active", vec!["c2"]);
        foreign_entity.subject_entity_id = "ent-other-alice".into();
        let owned = vec![mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]), foreign_entity];
        let report = report_of(&owned);
        assert_eq!(report.groups.len(), 2, "distinct entities never merge");
        assert_ne!(report.groups[0].group_key, report.groups[1].group_key);
        assert!(report.groups.iter().all(|g| g.operand_count == 1));

        // Same entity, two projects: two groups.
        let mut other_project = mk("f2", "5 hours", "2025-03-01", "active", vec!["c2"]);
        other_project.project = "public".into();
        let owned = vec![mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]), other_project];
        let report = report_of(&owned);
        assert_eq!(report.groups.len(), 2, "cross-project never merges");
        assert!(report.groups.iter().all(|g| g.operand_count == 1));

        // Case-exact scope lanes: PROD and prod never merge on unscoped reads.
        let mut upper = mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]);
        upper.scope = "PROD".into();
        upper.predicate = "quota".into();
        upper.fact_semantics = "state".into();
        let mut lower = mk("f2", "7 hours", "2025-03-01", "active", vec!["c2"]);
        lower.scope = "prod".into();
        lower.predicate = "quota".into();
        lower.fact_semantics = "state".into();
        let owned = vec![upper, lower];
        let report = report_of(&owned);
        assert_eq!(report.groups.len(), 2, "PROD and prod are exact separate lanes");
        assert!(report.groups.iter().all(|g| g.operand_count == 1), "never merged into 10 hours");

        // The same pair on a SCOPED read merges into one lane (base +
        // override semantics) — matching facts::query slot identity exactly.
        let mut staging = mk("f2", "5 hours", "2025-03-01", "active", vec!["c2"]);
        staging.scope = "staging".into();
        staging.predicate = "training_duration".into();
        let mut prod = mk("f1", "3 hours", "2025-03-01", "active", vec!["c1"]);
        prod.scope = "prod".into();
        prod.predicate = "training_duration".into();
        let owned = [staging, prod];
        let refs: Vec<OperandRef> = owned.iter().map(oref).collect();
        let empty: std::collections::HashSet<GroupKey> = std::collections::HashSet::new();
        let report = build_aggregation_report(refs, ResolutionCompleteness::Complete, "prod", &empty, &empty);
        assert_eq!(report.groups.len(), 1, "scoped read merges lanes like slot identity");
    }

    #[test]
    fn ungrounded_rows_never_enter() {
        let owned = [
            mk("f1", "3 hours", "2025-03-01", "active", vec![]),
            mk("f2", "1 hr", "2025-04-01", "active", vec!["c2"]),
        ];
        let report = report_of(&owned);
        assert_eq!(report.groups[0].operand_count, 1, "citationless rows drop out");
        assert_eq!(report.groups[0].operands[0].fact_id, "f2");
    }

    #[test]
    fn t7_powi_overflow_and_underflow_never_emit_zero() {
        // 1e-309 hours: scale 309 overflows 10f64.powi — the nonzero
        // mantissa must NEVER silently collapse into a zero summary.
        let tiny1 = format!("0.{}1 hours", "0".repeat(308));
        let tiny2 = format!("0.{}2 hours", "0".repeat(308));
        let owned = vec![
            mk("f1", &tiny1, "2025-03-01", "active", vec!["c1"]),
            mk("f2", &tiny2, "2025-03-02", "active", vec!["c2"]),
        ];
        let report = report_of(&owned);
        assert_eq!(report.groups.len(), 1);
        let g = &report.groups[0];
        assert!(g.numeric_summary.is_none(), "never a misleading zero summary: {:?}", g.numeric_summary);
        assert!(g.caveats.iter().any(|c| c == "numeric_precision_loss"), "precision-loss caveat required: {:?}", g.caveats);
        // Control: genuine zero operands keep their exact zero summary.
        let zeros = vec![
            mk("f1", "0.0 hours", "2025-03-01", "active", vec!["c1"]),
            mk("f2", "0.0 hours", "2025-03-02", "active", vec!["c2"]),
        ];
        let report = report_of(&zeros);
        let g = &report.groups[0];
        let n = g.numeric_summary.as_ref().expect("zero control keeps a summary");
        assert_eq!(n.sum, 0.0);
        assert_eq!(n.min, 0.0);
        assert_eq!(n.max, 0.0);
    }

    #[test]
    fn t3_canonical_measurement_identity_exactness() {
        // Strictly unit-distinct.
        assert_eq!(canonical_measurement_identity("1 mW").as_deref(), Some("1|mW"));
        assert_eq!(canonical_measurement_identity("1 MW").as_deref(), Some("1|MW"));
        assert_ne!(canonical_measurement_identity("1 mW"), canonical_measurement_identity("1 MW"));
        // Trailing fractional zeros are insignificant.
        assert_eq!(canonical_measurement_identity("1.0 mW"), canonical_measurement_identity("1 mW"));
        assert_eq!(canonical_measurement_identity("1.50 hours").as_deref(), Some("15e-1|hour"));
        // Unit alias canonicalization.
        assert_eq!(canonical_measurement_identity("3 hours"), canonical_measurement_identity("3 hrs"));
        assert_eq!(canonical_measurement_identity("3 hours").as_deref(), Some("3|hour"));
        // Currency symbol == ISO alias.
        assert_eq!(canonical_measurement_identity("$5"), canonical_measurement_identity("5 USD"));
        assert_eq!(canonical_measurement_identity("$5").as_deref(), Some("5|usd"));
        // Sign and zero normalization.
        assert_eq!(canonical_measurement_identity("-$5").as_deref(), Some("-5|usd"));
        assert_eq!(canonical_measurement_identity("-0 hours").as_deref(), Some("0|hour"));
        assert_eq!(canonical_measurement_identity("0.0 hours").as_deref(), Some("0|hour"));
        // i128-overflow fallback: still exact, still unit-distinct.
        let huge = format!("{} mW", "9".repeat(60));
        let huge_mw = format!("{} MW", "9".repeat(60));
        let id = canonical_measurement_identity(&huge).expect("huge measurement still carries identity");
        assert!(id.ends_with("|mW"), "unit preserved exactly: {id}");
        assert!(id.contains(&"9".repeat(60)), "exact digits preserved: {id}");
        assert_ne!(canonical_measurement_identity(&huge), canonical_measurement_identity(&huge_mw));
        // Non-measurements yield no identity.
        assert!(canonical_measurement_identity("painting").is_none());
        assert!(canonical_measurement_identity("5").is_none(), "bare numbers are not measurements");
    }

    #[test]
    fn retracted_and_superseded_rows_defensively_dropped() {
        let owned = vec![
            mk("f1", "3 hours", "2025-03-01", "retracted", vec!["c1"]),
            mk("f2", "5 hours", "2025-03-02", "superseded", vec!["c2"]),
            mk("f3", "9 hours", "2025-03-03", "unsupported", vec!["c3"]),
            mk("f4", "1 hr", "2025-04-01", "active", vec!["c4"]),
        ];
        let report = report_of(&owned);
        assert_eq!(report.groups[0].operand_count, 1, "only the active row survives");
        assert_eq!(report.groups[0].operands[0].fact_id, "f4");
    }
}
