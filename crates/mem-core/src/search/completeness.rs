//! M4-C evidence obligations & completeness certificates.
//!
//! The certificate is a pure, deterministic, in-memory accounting of which
//! evidence obligations the already-authorized response satisfies. It reads
//! no SQLite, holds no lock, makes no network or model calls, and never
//! points at evidence the caller did not receive: every supporting citation
//! is a subset of the response's own passage citations by construction. The
//! same function serves legacy search, the adaptive L0-L4 ladder,
//! soft-abstained responses and the concurrent-mutation fallback, so the
//! verdict can never drift across retrieval paths.

use crate::types::{
    CompletenessCertificate, CompletenessStatus, ConfidenceDimensions, EvidenceObligation, ObligationKind, ObligationStatus,
    SearchResponse,
};

fn obligation(kind: ObligationKind, label: &str, status: ObligationStatus, supporting_citations: Vec<String>, detail: String) -> EvidenceObligation {
    EvidenceObligation { kind, label: label.to_string(), status, supporting_citations, detail }
}

fn intent_label(intent: crate::search::plan::QueryIntent) -> &'static str {
    use crate::search::plan::QueryIntent::*;
    match intent {
        Single => "single",
        ListOrCount => "list_or_count",
        MultiHop => "multi_hop",
        Temporal => "temporal",
        CurrentState => "current_state",
        PreferenceInference => "preference_inference",
    }
}

/// Stemmed token set of a passage text, exactly the tokenizer the retrieval
/// pipeline itself uses — coverage evidence can never diverge from recall
/// evidence through a second tokenization opinion.
fn stemmed_tokens(text: &str) -> std::collections::HashSet<String> {
    crate::search::query_terms(text).into_iter().collect()
}

/// F5 qualifying supporting passages for multi-hop corroboration: a passage
/// only counts as corroborating evidence when it genuinely speaks to the
/// query — never zero-overlap backfill or single-token subset noise that the
/// retrieval pipeline legitimately returns as complementary fill.
///
/// Multipart queries: a passage qualifies iff it covers at least one
/// detected clause. Otherwise coverage is stemmed query-term overlap and a
/// passage qualifies when it covers enough of the query to be evidence:
/// every term of a single-term query, at least two terms AND half the terms,
/// a genuinely complementary hop (a term no strictly higher-coverage
/// passage covers), or one side of a two-term split hop.
/// Per-passage stemmed query-term coverage shared by every substantive-
/// support decision in this module (R1): multi-hop corroboration, multipart
/// clause satisfaction and single-token clause citation filtering all use
/// the SAME definition of substantive evidence, so an isolated actor mention
/// can never bypass one path after being rejected by another.
struct SupportCoverage {
    coverage: Vec<std::collections::HashSet<String>>,
    counts: Vec<usize>,
    q_len: usize,
}

impl SupportCoverage {
    fn compute(resp: &SearchResponse, query: &str) -> SupportCoverage {
        let q_terms: std::collections::HashSet<String> = crate::search::query_terms(query).into_iter().collect();
        let passage_tokens: Vec<std::collections::HashSet<String>> = resp.passages.iter().map(|p| stemmed_tokens(&p.text)).collect();
        let coverage: Vec<std::collections::HashSet<String>> = resp
            .passages
            .iter()
            .enumerate()
            .map(|(i, _)| q_terms.iter().filter(|t| passage_tokens[i].contains(*t)).cloned().collect())
            .collect();
        let counts: Vec<usize> = coverage.iter().map(|c| c.len()).collect();
        SupportCoverage { coverage, counts, q_len: q_terms.len() }
    }

    /// Substantive support: the passage genuinely speaks to the query —
    /// never zero-overlap backfill or isolated single-token noise. Exact
    /// rules: non-empty coverage AND either the query is single-term, or
    /// majority coverage (>= 2 terms covering at least half the query), or
    /// a genuine complementary hop (>= 2 terms with one no strictly
    /// higher-coverage passage covers), or unique-term coverage (a term NO
    /// other passage covers at all — legitimate unique-clause hops, while
    /// an isolated actor mention already covered by a comprehensive passage
    /// is rejected).
    fn is_substantive(&self, i: usize) -> bool {
        let covered = &self.coverage[i];
        if covered.is_empty() {
            return false;
        }
        if self.q_len <= 1 {
            return true;
        }
        if self.q_len == 2 {
            // Two-term queries: full coverage, or a unique term no other
            // passage covers at all (the legitimate unique-clause hop).
            return covered.len() == 2
                || covered.iter().any(|t| {
                    !self.coverage.iter().enumerate().any(|(j, other)| j != i && other.contains(t))
                });
        }
        // q_len >= 3 (S2): NEVER a 1-token passage — an isolated actor
        // mention like "Alice transferred 6 Mb" is not substantive even
        // when no other passage mentions the actor at all. Substantive
        // means >= 2 covered terms AND either majority coverage or a term
        // no strictly higher-coverage passage covers (genuine complement).
        if covered.len() < 2 {
            return false;
        }
        if covered.len() * 2 >= self.q_len {
            return true;
        }
        covered.iter().any(|t| {
            !self.coverage.iter().enumerate().any(|(j, other)| {
                self.counts[j] > self.counts[i] && other.contains(t)
            })
        })
    }
}

/// Certification-grade clause term sets (T4). Starts from the frozen
/// retrieval-safe multipart decomposition, strips pure temporal stems (a
/// decomposed "yesterday" riding one conjunct is never clause content), and
/// repairs the asymmetric "both <actor> and <actor> <predicate>" shape: the
/// shared predicate/pivots of the longer conjunct bind onto BOTH clauses,
/// so a passage must genuinely speak to each actor doing the asked thing —
/// "Alice transferred 6 Mb" covers neither "alic+finish" nor "bob+finish"
/// and can never pose as evidence for what both Alice and Bob finished.
fn certification_clauses(query: &str) -> Option<Vec<Vec<String>>> {
    let mp = crate::search::multipart::detect(query)?;
    if mp.clauses.len() < 2 {
        return None;
    }
    let temporal_stems = temporal_exclusion_stems();
    let strip = |terms: &[String]| -> Vec<String> {
        let filtered: Vec<String> = terms.iter().filter(|t| !temporal_stems.contains(t.as_str())).cloned().collect();
        if filtered.is_empty() { terms.to_vec() } else { filtered }
    };
    let mut clauses: Vec<Vec<String>> = mp.clauses.iter().map(|c| strip(c)).collect();
    if clauses.len() == 2 {
        let left = clauses[0].clone();
        let right = clauses[1].clone();
        // Non-temporal topic terms of the whole query that appear in
        // NEITHER conjunct — pivots sitting outside the pair frame, like
        // "hobbies" in "What hobbies do both Alice and Bob enjoy?".
        let topic = temporal_topic_terms(query);
        let mut outside: Vec<String> = topic
            .iter()
            .filter(|t| !left.contains(*t) && !right.contains(*t))
            .cloned()
            .collect();
        outside.sort();
        // Detect the "both <left> and <right>" frame before rebinding.
        let lower = query.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase();
        if lower.contains("both ") && lower.contains(" and ") {
            let merge = |base: &[String], extra: &[String]| -> Vec<String> {
                let mut out: Vec<String> = base.to_vec();
                for t in extra {
                    if !out.contains(t) {
                        out.push(t.clone());
                    }
                }
                out
            };
            if left.len() == 1 && right.len() >= 2 {
                // The right conjunct carries actor + shared predicate tail:
                // everything after its first (actor) token binds onto both.
                let shared: Vec<String> = right[1..].iter().chain(outside.iter()).cloned().collect();
                clauses[0] = merge(&left, &shared);
                clauses[1] = merge(&right, &outside);
            } else if right.len() == 1 && left.len() >= 2 {
                let shared: Vec<String> = left[1..].iter().chain(outside.iter()).cloned().collect();
                clauses[1] = merge(&right, &shared);
                clauses[0] = merge(&left, &outside);
            }
        }
    }
    Some(clauses)
}

fn qualifying_supporting_passages<'p>(resp: &'p SearchResponse, query: &str, cov: &SupportCoverage) -> Vec<&'p crate::types::PassageHit> {
    // Multipart clause support: covering every term of a multi-term clause
    // is genuine support; a ONE-TOKEN clause (typically the shared actor
    // the decomposition could not subtract) must additionally clear the
    // same substantive-evidence bar as every other path — an isolated
    // actor mention like "Alice transferred 6 Mb" never corroborates.
    if let Some(clauses) = certification_clauses(query) {
        return resp
            .passages
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                let tokens = stemmed_tokens(&p.text);
                clauses.iter().any(|clause| {
                    clause.iter().all(|t| tokens.contains(t)) && (clause.len() >= 2 || cov.is_substantive(*i))
                })
            })
            .map(|(_, p)| p)
            .collect();
    }
    resp.passages
        .iter()
        .enumerate()
        .filter(|(i, _)| cov.is_substantive(*i))
        .map(|(_, p)| p)
        .collect()
}

/// Deterministic lexical coverage dimension. The debug-only
/// `idf_union_coverage` is honored verbatim when present; in normal
/// production (where it is always `None`) coverage is recomputed exactly
/// from the pipeline's own tokenizer: the fraction of deduplicated stemmed
/// query terms covered by the union of stemmed passage tokens. Pure,
/// in-memory, zero drift with recall tokenization — never a silent 0.0 for
/// an accepted, passage-bearing response.
fn lexical_coverage(resp: &SearchResponse, query: &str) -> f64 {
    if let Some(v) = resp.idf_union_coverage {
        return v.clamp(0.0, 1.0);
    }
    if resp.passages.is_empty() {
        return 0.0;
    }
    let query_terms: std::collections::HashSet<String> = crate::search::query_terms(query).into_iter().collect();
    if query_terms.is_empty() {
        return 0.0;
    }
    let mut passage_union: std::collections::HashSet<String> = std::collections::HashSet::new();
    for p in &resp.passages {
        passage_union.extend(stemmed_tokens(&p.text));
    }
    let covered = query_terms.iter().filter(|t| passage_union.contains(*t)).count();
    (covered as f64 / query_terms.len() as f64).clamp(0.0, 1.0)
}

/// Build the deterministic completeness certificate for one already-authorized
/// response. Pure over `(resp, query, as_of, plan)`: same inputs always yield
/// the identical certificate regardless of which retrieval path produced them.
/// Non-temporal topic terms of a query for temporal-evidence relevance
/// (R2): stemmed query terms minus pure temporal vocabulary (relative time
/// words, calendar stems, years, number words) and generic event verbs.
/// What remains is the subject matter the evidence must actually talk
/// about — "What did Alice finish yesterday?" yields {alic, finish}, so a
/// zero-overlap passage can never pose as temporal evidence.
/// Stem-aware temporal exclusion set: every entry passes through the
/// pipeline's own stemmer — never hand-guessed stems ("before" stems to
/// "befor", and an unstemmed exclusion list would leak connective stems
/// into topic and clause-content sets).
fn temporal_exclusion_stems() -> std::collections::HashSet<String> {
    const TEMPORAL: &[&str] = &[
        "yesterday", "today", "tomorrow", "last", "week", "month", "year", "day", "ago", "before", "after",
        "since", "during", "recent", "recently", "now", "tonight", "morning", "evening", "afternoon", "night",
        "until", "through", "between",
    ];
    TEMPORAL.iter().map(|w| crate::search::stem_token(w)).chain(
        crate::temporal::MONTH_NAMES_FOR_STEM_FILTER.iter().map(|name| crate::search::stem_token(name))
    ).collect()
}

fn temporal_topic_terms(query: &str) -> std::collections::HashSet<String> {
    const EVENT_VERBS: &[&str] = &["happen", "occur", "did", "done", "do", "take", "took"];
    // Structural framing is never topic content: enumeration cues and
    // quantifiers frame the QUESTION, they say nothing about the subject
    // matter a passage must speak to.
    const STRUCTURAL: &[&str] = &["list", "enumerate", "all", "both", "every", "each"];
    let stemmed_set = |words: &[&str]| -> std::collections::HashSet<String> {
        words.iter().map(|w| crate::search::stem_token(w)).collect()
    };
    let temporal_stems = temporal_exclusion_stems();
    let event_stems = stemmed_set(EVENT_VERBS);
    let structural_stems = stemmed_set(STRUCTURAL);
    crate::search::query_terms(query)
        .into_iter()
        .filter(|t| {
            if temporal_stems.contains(t.as_str()) || event_stems.contains(t.as_str()) || structural_stems.contains(t.as_str()) {
                return false;
            }
            // 4-digit years and pure number words/digits are temporal, not topic.
            if t.len() == 4 && t.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
            if t.chars().all(|c| c.is_ascii_digit()) {
                return false;
            }
            const NUMWORD_STEMS: &[&str] = &[
                "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
                "first", "second", "third",
            ];
            !NUMWORD_STEMS.contains(&t.as_str())
        })
        .collect()
}

/// Non-sentence-initial capitalized proper-noun stems of the query,
/// filtered against the topic-term set (T4): the named actors the question
/// is actually ABOUT. Sentence-initial capitals are excluded — capitalization
/// there is ordinary orthography, not a proper-noun signal.
fn proper_noun_actor_stems(query: &str, topic_terms: &std::collections::HashSet<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (i, word) in query.split_whitespace().enumerate() {
        if i == 0 {
            continue;
        }
        let clean: String = word.chars().filter(|c| c.is_alphabetic()).collect();
        if clean.len() < 2 || !clean.chars().next().is_some_and(|c| c.is_uppercase()) {
            continue;
        }
        let stem = crate::search::stem_token(&clean.to_ascii_lowercase());
        if topic_terms.contains(&stem) && !out.contains(&stem) {
            out.push(stem);
        }
    }
    out
}

/// Strict temporal topic relevance (S3+T4): a passage must genuinely speak
/// to the asked subject matter, not merely share one incidental token.
/// topic_terms.len() <= 3 requires ALL of them — the actor AND the action
/// AND the object ("Bob finished the audit" shares finish+audit with "Did
/// Alice finish the audit?" but never the asked actor, so it is not
/// evidence about what ALICE finished). Longer topic sets are actor-bound:
/// EVERY named proper-noun actor stem must be present, at least one
/// non-actor term must match, and total coverage needs majority with a
/// floor of two.
fn is_temporally_relevant(tokens: &std::collections::HashSet<String>, query: &str, topic_terms: &std::collections::HashSet<String>) -> bool {
    if topic_terms.is_empty() {
        return true;
    }
    if topic_terms.len() <= 3 {
        return topic_terms.iter().all(|t| tokens.contains(t));
    }
    let actors = proper_noun_actor_stems(query, topic_terms);
    if !actors.iter().all(|a| tokens.contains(a)) {
        return false;
    }
    let matched = topic_terms.iter().filter(|t| tokens.contains(*t)).count();
    let matched_non_actor = topic_terms.iter().filter(|t| tokens.contains(*t) && !actors.contains(*t)).count();
    matched_non_actor >= 1 && matched >= 2 && matched * 2 >= topic_terms.len()
}

pub fn build_completeness_certificate(
    resp: &SearchResponse,
    query: &str,
    as_of: &str,
    plan: &crate::search::plan::QueryPlan,
) -> CompletenessCertificate {
    let passage_citations: Vec<String> = resp.passages.iter().map(|p| p.citation.clone()).collect();
    let mut obligations = Vec::new();
    let mut temporal_aligned: Option<bool> = None;
    // Shared substantive-support coverage (R1): one computation backing the
    // multi-hop corroboration filter, the multipart clause satisfaction
    // filter and the single-token clause citation filter.
    let cov = SupportCoverage::compute(resp, query);

    // 1. acceptance_verified — always generated. An accepted response is
    // verified by the acceptance pipeline itself; anything else quotes the
    // exact abstention rationale or status verbatim.
    if resp.status == "ok" {
        obligations.push(obligation(
            ObligationKind::AcceptanceVerified,
            "acceptance_verified",
            ObligationStatus::Satisfied,
            passage_citations.clone(),
            format!("acceptance pipeline returned status \"ok\" with {} passage(s)", resp.passages.len()),
        ));
    } else {
        let detail = if !resp.abstention_reasons.is_empty() {
            format!("acceptance abstained: {}", resp.abstention_reasons.join("; "))
        } else {
            format!("acceptance returned status {:?}", resp.status)
        };
        obligations.push(obligation(ObligationKind::AcceptanceVerified, "acceptance_verified", ObligationStatus::Missing, vec![], detail));
    }

    // 2. conflict_free — always generated.
    if resp.status == "conflicting_evidence" {
        obligations.push(obligation(
            ObligationKind::ConflictFree,
            "conflict_free",
            ObligationStatus::Missing,
            vec![],
            "response status is \"conflicting_evidence\": equally authoritative revisions disagree".to_string(),
        ));
    } else {
        obligations.push(obligation(
            ObligationKind::ConflictFree,
            "conflict_free",
            ObligationStatus::Satisfied,
            vec![],
            "no conflicting_evidence status".to_string(),
        ));
    }

    // 3. clause_coverage — one obligation per detected clause of a structural
    // multi-part question. A passage covers a clause when its stemmed tokens
    // include EVERY distinctive stemmed term of that clause (the clause term
    // sets are already intersection-free by multipart construction, so a
    // single-term clause reduces to that one distinctive term being present).
    let mut clause_covering_indices: Vec<Vec<usize>> = Vec::new();
    if let Some(clauses) = certification_clauses(query) {
        let passage_tokens: Vec<std::collections::HashSet<String>> =
            resp.passages.iter().map(|p| stemmed_tokens(&p.text)).collect();
        for (idx, content_terms) in clauses.iter().enumerate() {
            let label = format!("clause_{}", idx + 1);
            // T4: the certification clause term sets are already
            // temporal-stripped and predicate-bound — a passage covers the
            // clause only when it speaks to EVERY term, so the transferred-
            // megabytes passage can never pose as evidence for what both
            // actors finished or enjoyed.
            let mut covering: Vec<String> = Vec::new();
            let mut indices: Vec<usize> = Vec::new();
            for (i, (p, tokens)) in resp.passages.iter().zip(passage_tokens.iter()).enumerate() {
                // R1: a one-token clause (typically the shared actor the
                // decomposition could not subtract) is only covered by
                // SUBSTANTIVE passages — an isolated actor mention like
                // "Alice transferred 6 Mb" is never cited as covering it.
                if content_terms.iter().all(|t| tokens.contains(t)) && (content_terms.len() >= 2 || cov.is_substantive(i)) {
                    covering.push(p.citation.clone());
                    indices.push(i);
                }
            }
            clause_covering_indices.push(indices);
            if covering.is_empty() {
                obligations.push(obligation(
                    ObligationKind::ClauseCoverage,
                    &label,
                    ObligationStatus::Missing,
                    vec![],
                    format!("no returned passage covers every distinctive term of {label} ({})", content_terms.join(", ")),
                ));
            } else {
                let detail = format!("{} passage(s) cover every distinctive term of {label}", covering.len());
                obligations.push(obligation(ObligationKind::ClauseCoverage, &label, ObligationStatus::Satisfied, covering, detail));
            }
        }
    }

    // Evidence requirements are needed by the temporal step (unresolved
    // constraint visibility, S4) as well as the breadth step — computed
    // once, ahead of both.
    let req = crate::search::plan::evidence_requirements(query, plan);

    // 4. temporal_window — when the query resolves to an explicit or
    // as_of-relative window, certified against the EXACT window (R2): the
    // padded recall window exists for soft ranking, but a certificate
    // asserting in-window evidence must never count near-boundary padding.
    // Evidence must also be TOPIC-RELEVANT: a zero-overlap passage ("The
    // train was delayed.") inside the window is not evidence about the
    // asked subject and never satisfies — nor crowds out — the obligation.
    if let Some(window) = crate::temporal::parse_temporal_query_exact_as_of(query, as_of) {
        let topic_terms = temporal_topic_terms(query);
        let relevant: Vec<&crate::types::PassageHit> = resp
            .passages
            .iter()
            .filter(|p| is_temporally_relevant(&stemmed_tokens(&p.text), query, &topic_terms))
            .collect();
        // S5 per-clause temporal alignment: a multipart question asks about
        // EVERY clause's slice of the window — one in-window clause can
        // never carry an out-of-window sibling.
        if clause_covering_indices.len() >= 2 {
            let mut any_missing = false;
            let mut any_undated = false;
            let mut missing_labels: Vec<String> = Vec::new();
            let mut in_window_cites: Vec<String> = Vec::new();
            for (idx, indices) in clause_covering_indices.iter().enumerate() {
                let in_window: Vec<usize> = indices
                    .iter()
                    .copied()
                    .filter(|i| crate::search::temporal_in_window(&resp.passages[*i].occurred_at, &window))
                    .collect();
                if !in_window.is_empty() {
                    for i in in_window {
                        in_window_cites.push(resp.passages[i].citation.clone());
                    }
                } else if !indices.is_empty() && indices.iter().all(|i| resp.passages[*i].occurred_at.trim().is_empty()) {
                    any_undated = true;
                } else {
                    any_missing = true;
                    missing_labels.push(format!("clause_{}", idx + 1));
                }
            }
            in_window_cites.sort();
            in_window_cites.dedup();
            if any_missing {
                temporal_aligned = Some(false);
                obligations.push(obligation(
                    ObligationKind::TemporalWindow,
                    "temporal_window",
                    ObligationStatus::Missing,
                    vec![],
                    format!("{}: no covering passage inside exact window {}..={}", missing_labels.join(", "), window.start, window.end),
                ));
            } else if any_undated {
                temporal_aligned = None;
                obligations.push(obligation(
                    ObligationKind::TemporalWindow,
                    "temporal_window",
                    ObligationStatus::Unknown,
                    vec![],
                    "covering passages for some clauses carry no occurred_at date".to_string(),
                ));
            } else {
                temporal_aligned = Some(true);
                obligations.push(obligation(
                    ObligationKind::TemporalWindow,
                    "temporal_window",
                    ObligationStatus::Satisfied,
                    in_window_cites,
                    format!("every clause has covering evidence inside exact window {}..={}", window.start, window.end),
                ));
            }
        } else {
        let in_window: Vec<String> = relevant
            .iter()
            .filter(|p| crate::search::temporal_in_window(&p.occurred_at, &window))
            .map(|p| p.citation.clone())
            .collect();
        if !in_window.is_empty() {
            temporal_aligned = Some(true);
            obligations.push(obligation(
                ObligationKind::TemporalWindow,
                "temporal_window",
                ObligationStatus::Satisfied,
                in_window,
                format!("relevant passage occurred_at inside exact window {}..={}", window.start, window.end),
            ));
        } else if !relevant.is_empty() && relevant.iter().all(|p| p.occurred_at.trim().is_empty()) {
            temporal_aligned = None;
            obligations.push(obligation(
                ObligationKind::TemporalWindow,
                "temporal_window",
                ObligationStatus::Unknown,
                vec![],
                "relevant returned passages carry no occurred_at date".to_string(),
            ));
        } else {
            temporal_aligned = Some(false);
            obligations.push(obligation(
                ObligationKind::TemporalWindow,
                "temporal_window",
                ObligationStatus::Missing,
                vec![],
                format!("no relevant passage occurred_at falls inside exact window {}..={}", window.start, window.end),
            ));
        }
        }
    } else if req.temporal {
        // S4 unresolved temporal visibility: a temporal cue the exact
        // resolver cannot ground ("last weekend", "recently", an
        // unparseable between-range) is still a real requirement. It must
        // surface as an honest obligation — never silently drop to a
        // complete certificate.
        if resp.passages.is_empty() {
            temporal_aligned = Some(false);
            obligations.push(obligation(
                ObligationKind::TemporalWindow,
                "temporal_window",
                ObligationStatus::Missing,
                vec![],
                "unresolved_temporal_constraint: no passages returned for a temporal requirement the exact resolver could not ground".to_string(),
            ));
        } else {
            temporal_aligned = None;
            obligations.push(obligation(
                ObligationKind::TemporalWindow,
                "temporal_window",
                ObligationStatus::Unknown,
                vec![],
                "unresolved_temporal_constraint: temporal cue could not be resolved to an exact date window".to_string(),
            ));
        }
    }

    // 5. Evidence-requirement breadth obligations (F2): multi-hop synthesis
    // needs corroborating independent sources; open-world enumeration can
    // never be closed-world certified from passage recall alone. The two
    // signals are orthogonal — a query can be both at once.

    // F5 support-gated corroboration for multi-hop requirements: not every
    // returned revision counts — only qualifying SUPPORTING passages, and
    // independent sources are article-level identities so two revisions of
    // the same document count as one source.
    if req.multi_hop {
        let qualifying = qualifying_supporting_passages(resp, query, &cov);
        let mut sources: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for p in &qualifying {
            let identity = if !p.article_id.is_empty() { p.article_id.as_str() } else { p.revision.as_str() };
            sources.insert(identity);
        }
        match sources.len() {
            0 => obligations.push(obligation(
                ObligationKind::MultiSourceBreadth,
                "multi_source_breadth",
                ObligationStatus::Missing,
                vec![],
                "no qualifying supporting passage returned for multi-hop intent".to_string(),
            )),
            1 => obligations.push(obligation(
                ObligationKind::MultiSourceBreadth,
                "multi_source_breadth",
                ObligationStatus::Unknown,
                vec![],
                "single independent source corroborates the multi-hop answer".to_string(),
            )),
            _ => {
                let mut cites: Vec<String> = qualifying.iter().map(|p| p.citation.clone()).collect();
                cites.sort();
                cites.dedup();
                obligations.push(obligation(
                    ObligationKind::MultiSourceBreadth,
                    "multi_source_breadth",
                    ObligationStatus::Satisfied,
                    cites,
                    format!("{} independent sources corroborate the multi-hop answer", sources.len()),
                ))
            }
        }
    }

    // Open-world enumeration honesty: passage recall can never certify an
    // exhaustive census. Whenever the query enumerates this obligation is
    // explicitly labeled `open_world_enumeration` — including pure
    // ListOrCount and preference+enumeration questions, since the open-world
    // census honesty (not source breadth) is exactly what it certifies.
    // `multi_source_breadth` remains the label for multi-hop corroboration
    // without enumeration.
    if req.enumeration {
        let label = "open_world_enumeration";
        if resp.passages.is_empty() {
            obligations.push(obligation(
                ObligationKind::MultiSourceBreadth,
                label,
                ObligationStatus::Missing,
                vec![],
                "no passages returned for enumeration requirement".to_string(),
            ));
        } else {
            let revisions: std::collections::BTreeSet<&str> = resp.passages.iter().map(|p| p.revision.as_str()).collect();
            obligations.push(obligation(
                ObligationKind::MultiSourceBreadth,
                label,
                ObligationStatus::Unknown,
                vec![],
                format!(
                    "open_world_enumeration: {} distinct source revisions returned; exhaustive count cannot be closed-world certified from passage recall alone",
                    revisions.len()
                ),
            ));
        }
    }

    let satisfied_count = obligations.iter().filter(|o| o.status == ObligationStatus::Satisfied).count();
    let missing_count = obligations.iter().filter(|o| o.status == ObligationStatus::Missing).count();
    let unknown_count = obligations.iter().filter(|o| o.status == ObligationStatus::Unknown).count();

    // Roll-up verdict. Content obligations are the evidence-bearing kinds —
    // acceptance/conflict meta-obligations never count as content coverage.
    let content_satisfied = obligations
        .iter()
        .any(|o| o.status == ObligationStatus::Satisfied && matches!(o.kind, ObligationKind::ClauseCoverage | ObligationKind::TemporalWindow | ObligationKind::MultiSourceBreadth));
    let status = if resp.passages.is_empty() || (resp.status == "insufficient_context" && !content_satisfied) {
        CompletenessStatus::Insufficient
    } else if resp.status == "ok" && missing_count == 0 && unknown_count == 0 {
        CompletenessStatus::Complete
    } else {
        CompletenessStatus::Partial
    };

    let consistency = if resp.status == "conflicting_evidence" {
        "conflicting_evidence"
    } else if resp.status == "insufficient_context" {
        "abstained"
    } else {
        "consistent"
    };

    CompletenessCertificate {
        status,
        intent: intent_label(plan.intent).to_string(),
        obligations,
        satisfied_count,
        missing_count,
        unknown_count,
        dimensions: ConfidenceDimensions {
            lexical_coverage: lexical_coverage(resp, query),
            grounding_ok: !resp.passages.is_empty() && resp.passages.iter().all(|p| !p.citation.is_empty() && !p.revision.is_empty()),
            temporal_aligned,
            consistency: consistency.to_string(),
            completeness: status,
        },
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PassageHit, SearchResponse};

    fn hit(rank: u32, revision: &str, text: &str, occurred_at: &str) -> PassageHit {
        hit_article(rank, revision, &format!("article-{revision}"), text, occurred_at)
    }

    fn hit_article(rank: u32, revision: &str, article_id: &str, text: &str, occurred_at: &str) -> PassageHit {
        PassageHit {
            rank,
            passage_id: format!("{revision}#p1"),
            revision: revision.to_string(),
            article_id: article_id.into(),
            section: "s".into(),
            text: text.to_string(),
            citation: format!("cite-{revision}-p1"),
            scope: String::new(),
            provenance: String::new(),
            effective_from: String::new(),
            effective_until: String::new(),
            occurred_at: occurred_at.to_string(),
        }
    }

    fn resp(status: &str, passages: Vec<PassageHit>) -> SearchResponse {
        SearchResponse {
            status: status.to_string(),
            query: "q".into(),
            passages,
            confidence: "uncertain".into(),
            top_margin: None,
            effective_time: "2026-01-10".into(),
            qa_margin: None,
            idf_union_coverage: None,
            qa_passages: None,
            abstention_reasons: vec![],
            execution: None,
            completeness: None,
        }
    }

    fn plan(intent: crate::search::plan::QueryIntent) -> crate::search::plan::QueryPlan {
        crate::search::plan::QueryPlan { intent, expanded_recall: false, intent_weights: crate::search::plan::IntentWeights::default() }
    }

    fn find<'c>(cert: &'c CompletenessCertificate, kind: ObligationKind, label: &str) -> &'c EvidenceObligation {
        cert.obligations.iter().find(|o| o.kind == kind && o.label == label).expect("obligation exists")
    }

    #[test]
    fn single_clause_ok_is_complete_and_consistent() {
        let r = resp("ok", vec![hit(1, "r1", "Alice lives in Paris.", "2026-01-01")]);
        let cert = build_completeness_certificate(&r, "Where does Alice live?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        assert_eq!(cert.status, CompletenessStatus::Complete);
        assert_eq!(find(&cert, ObligationKind::AcceptanceVerified, "acceptance_verified").status, ObligationStatus::Satisfied);
        assert_eq!(find(&cert, ObligationKind::ConflictFree, "conflict_free").status, ObligationStatus::Satisfied);
        assert!(cert.is_consistent(&r), "counts partition and citations subset: {cert:?}");
        assert_eq!(cert.dimensions.consistency, "consistent");
        assert!(cert.dimensions.grounding_ok);
    }

    #[test]
    fn strict_insufficient_context_is_insufficient() {
        let r = resp("insufficient_context", vec![]);
        let cert = build_completeness_certificate(&r, "Where does Alice live?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        assert_eq!(cert.status, CompletenessStatus::Insufficient);
        assert_eq!(find(&cert, ObligationKind::AcceptanceVerified, "acceptance_verified").status, ObligationStatus::Missing);
        assert!(cert.is_consistent(&r));
    }

    #[test]
    fn conflicting_evidence_is_never_complete() {
        let r = resp("conflicting_evidence", vec![hit(1, "r1", "Alice lives in Paris.", "2026-01-01")]);
        let cert = build_completeness_certificate(&r, "Where does Alice live?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        assert_eq!(find(&cert, ObligationKind::ConflictFree, "conflict_free").status, ObligationStatus::Missing);
        assert_ne!(cert.status, CompletenessStatus::Complete);
        assert_eq!(cert.dimensions.consistency, "conflicting_evidence");
        assert!(cert.is_consistent(&r));
    }

    #[test]
    fn multipart_clause_coverage_drives_complete_vs_partial() {
        let query = "When was the database approved, and when did the migration finish?";
        let both = resp("ok", vec![
            hit(1, "r1", "The database approved milestone happened in March.", ""),
            hit(2, "r2", "The migration finish date was April.", ""),
        ]);
        let cert = build_completeness_certificate(&both, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        assert_eq!(find(&cert, ObligationKind::ClauseCoverage, "clause_1").status, ObligationStatus::Satisfied, "{cert:?}");
        assert_eq!(find(&cert, ObligationKind::ClauseCoverage, "clause_2").status, ObligationStatus::Satisfied, "{cert:?}");
        assert!(!find(&cert, ObligationKind::ClauseCoverage, "clause_1").supporting_citations.is_empty());
        assert!(cert.is_consistent(&both));

        // Soft-abstained partial coverage: only clause 1 evidenced.
        let partial = resp("insufficient_context", vec![
            hit(1, "r1", "The database approved milestone happened in March.", ""),
        ]);
        let cert = build_completeness_certificate(&partial, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        assert_eq!(find(&cert, ObligationKind::ClauseCoverage, "clause_1").status, ObligationStatus::Satisfied);
        assert_eq!(find(&cert, ObligationKind::ClauseCoverage, "clause_2").status, ObligationStatus::Missing);
        assert_eq!(cert.status, CompletenessStatus::Partial, "one content obligation satisfied keeps soft-abstained partial: {cert:?}");
        assert!(cert.is_consistent(&partial));
    }

    #[test]
    fn temporal_window_alignment_three_way() {
        let query = "what happened yesterday";
        // In-window occurred_at satisfies.
        let inw = resp("ok", vec![hit(1, "r1", "The team shipped the release.", "2026-01-09")]);
        let cert = build_completeness_certificate(&inw, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Satisfied);
        assert_eq!(cert.dimensions.temporal_aligned, Some(true));

        // Dated but out-of-window is Missing with aligned=false.
        let out = resp("ok", vec![hit(1, "r1", "The team shipped the release.", "2020-05-01")]);
        let cert = build_completeness_certificate(&out, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Missing);
        assert_eq!(cert.dimensions.temporal_aligned, Some(false));

        // Undated passages are honestly Unknown.
        let undated = resp("ok", vec![hit(1, "r1", "The team shipped the release.", "")]);
        let cert = build_completeness_certificate(&undated, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Unknown);
        assert_eq!(cert.dimensions.temporal_aligned, None);
        assert_eq!(cert.status, CompletenessStatus::Partial, "unknown obligation blocks Complete");
    }

    #[test]
    fn multi_source_breadth_open_world_honesty() {
        // ListOrCount with passages: NEVER satisfied — open-world enumeration
        // cannot be certified from passage recall; never falsely Complete.
        let r = resp("ok", vec![
            hit(1, "r1", "Alice enjoys violin.", ""),
            hit(2, "r2", "Alice enjoys climbing.", ""),
        ]);
        let cert = build_completeness_certificate(&r, "what activities does Alice enjoy", "2026-01-10", &plan(crate::search::plan::QueryIntent::ListOrCount));
        let ob = find(&cert, ObligationKind::MultiSourceBreadth, "open_world_enumeration");
        assert_eq!(ob.status, ObligationStatus::Unknown);
        assert!(ob.detail.contains("open_world_enumeration"), "{:?}", ob.detail);
        assert_ne!(cert.status, CompletenessStatus::Complete, "open-world list/count never certifies complete");

        // MultiHop: two distinct revisions satisfy; one revision is Unknown.
        let multi2 = resp("ok", vec![
            hit(1, "r1", "Alice adopted the dog in March.", ""),
            hit(2, "r2", "The dog settled into the apartment.", ""),
        ]);
        let cert = build_completeness_certificate(&multi2, "who adopted the dog and where did it settle", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        assert_eq!(find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth").status, ObligationStatus::Satisfied);

        let multi1 = resp("ok", vec![hit(1, "r1", "Alice adopted the dog in March.", "")]);
        let cert = build_completeness_certificate(&multi1, "who adopted the dog and where did it settle", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        assert_eq!(find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth").status, ObligationStatus::Unknown);
    }

    #[test]
    fn phantom_citation_breaks_consistency() {
        let r = resp("ok", vec![hit(1, "r1", "Alice lives in Paris.", "2026-01-01")]);
        let mut cert = build_completeness_certificate(&r, "Where does Alice live?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        assert!(cert.is_consistent(&r));
        cert.obligations[0].supporting_citations.push("phantom-citation".to_string());
        assert!(!cert.is_consistent(&r), "a citation not present in the response must fail the invariant");
        // Count corruption also fails.
        let mut cert = build_completeness_certificate(&r, "Where does Alice live?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        cert.satisfied_count += 1;
        assert!(!cert.is_consistent(&r));
    }
    #[test]
    fn lexical_coverage_falls_back_to_stemmed_union_when_debug_field_absent() {
        // Production shape: idf_union_coverage is None. Full coverage of a
        // single-term query yields exactly 1.0 — never the silent 0.0.
        let r = resp("ok", vec![hit(1, "r1", "Alice plays violin in Paris", "")]);
        let cert = build_completeness_certificate(&r, "violin", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        assert_eq!(cert.dimensions.lexical_coverage, 1.0, "single covered term: exact 1.0");

        // Half coverage: one of two distinct query terms appears.
        let cert = build_completeness_certificate(&r, "violin piano", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        assert!((cert.dimensions.lexical_coverage - 0.5).abs() < 1e-9, "one of two terms: exact 0.5, got {}", cert.dimensions.lexical_coverage);

        // Zero coverage: no overlap at all.
        let cert = build_completeness_certificate(&r, "quantum chromodynamics", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        assert_eq!(cert.dimensions.lexical_coverage, 0.0, "no overlap: 0.0");

        // Empty passages short-circuit to 0.0 regardless of the query.
        let empty = resp("insufficient_context", vec![]);
        let cert = build_completeness_certificate(&empty, "violin", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        assert_eq!(cert.dimensions.lexical_coverage, 0.0);

        // Explicit debug value is honored verbatim (clamped).
        let mut with_debug = resp("ok", vec![hit(1, "r1", "Alice plays violin in Paris", "")]);
        with_debug.idf_union_coverage = Some(0.42);
        let cert = build_completeness_certificate(&with_debug, "violin piano", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        assert!((cert.dimensions.lexical_coverage - 0.42).abs() < 1e-9, "debug value honored: {}", cert.dimensions.lexical_coverage);
    }

    #[test]
    fn f5_backfill_never_counts_as_corroboration() {
        // The reviewer's exact reproduction: a comprehensive single-source
        // passage plus irrelevant single-token-subset backfill. The backfill
        // must never count as an independent corroborating source, never
        // appear in supporting citations, and the verdict must never be
        // Complete.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice and Bob both enjoy painting and poetry", ""),
            hit_article(2, "r2", "a2", "Bob transferred 6 Mb while testing the planned rollout", ""),
        ]);
        let cert = build_completeness_certificate(&r, "What do both Alice and Bob enjoy?", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let ob = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
        assert_eq!(ob.status, ObligationStatus::Unknown, "backfill is not corroboration: {ob:?}");
        assert!(!ob.supporting_citations.iter().any(|c| c == "cite-r2-p1"), "backfill citation never cited: {:?}", ob.supporting_citations);
        assert_ne!(cert.status, CompletenessStatus::Complete, "never falsely complete");
        assert_eq!(cert.status, CompletenessStatus::Partial);
    }

    #[test]
    fn f5_same_article_two_revisions_is_one_source() {
        let r = resp("ok", vec![
            hit_article(1, "r1", "same-doc", "Alice adopted the dog in March.", ""),
            hit_article(2, "r2", "same-doc", "The dog settled into the apartment.", ""),
        ]);
        let cert = build_completeness_certificate(&r, "who adopted the dog and where did it settle", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let ob = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
        assert_eq!(ob.status, ObligationStatus::Unknown, "two revisions of one article are one source: {ob:?}");
        assert_eq!(cert.status, CompletenessStatus::Partial);
    }

    #[test]
    fn f5_genuine_split_hop_is_satisfied_citing_only_support() {
        // Two distinct articles each covering a genuine share of the query,
        // plus a third irrelevant backfill passage that must be excluded
        // from the corroboration citations.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice adopted the dog in March.", ""),
            hit_article(2, "r2", "a2", "The dog settled into the apartment.", ""),
            hit_article(3, "r3", "a3", "Zebra migrations cross the savannah.", ""),
        ]);
        let cert = build_completeness_certificate(&r, "who adopted the dog and where did it settle", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let ob = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
        assert_eq!(ob.status, ObligationStatus::Satisfied, "genuine two-hop corroboration: {ob:?}");
        assert!(ob.supporting_citations.iter().any(|c| c == "cite-r1-p1"));
        assert!(ob.supporting_citations.iter().any(|c| c == "cite-r2-p1"));
        assert!(!ob.supporting_citations.iter().any(|c| c == "cite-r3-p1"), "irrelevant backfill never cited: {:?}", ob.supporting_citations);
    }

    #[test]
    fn f5_multipart_single_source_is_unknown() {
        // Multipart query: one passage covering BOTH clauses plus one
        // irrelevant passage covering neither — one independent source only.
        let query = "Who adopted the dog and where did it settle?";
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice adopted the dog in March. The dog settled into the apartment.", ""),
            hit_article(2, "r2", "a2", "Zebra migrations cross the savannah.", ""),
        ]);
        let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let ob = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
        assert_eq!(ob.status, ObligationStatus::Unknown, "single source covering both clauses is still one source: {ob:?}");
    }

    #[test]
    fn f2_enumeration_plus_multihop_carries_both_obligations() {
        // Orthogonal requirements: an enumerating multi-hop query carries
        // the support-gated breadth obligation AND the open-world
        // enumeration obligation — never collapsed into one.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice and Bob both enjoy painting.", ""),
            hit_article(2, "r2", "a2", "Bob enjoys gardening.", ""),
        ]);
        let cert = build_completeness_certificate(&r, "List hobbies both Alice and Bob enjoy", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let breadth = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
        let enumeration = find(&cert, ObligationKind::MultiSourceBreadth, "open_world_enumeration");
        assert_eq!(enumeration.status, ObligationStatus::Unknown, "{enumeration:?}");
        assert!(enumeration.detail.contains("open_world_enumeration"));
        assert_ne!(cert.status, CompletenessStatus::Complete, "enumeration + multihop never falsely complete: {cert:?}");
        let _ = breadth;
    }

    #[test]
    fn f2_preference_enumeration_never_complete() {
        // A preference inference that enumerates is still open-world: never
        // Complete even when acceptance is fine.
        let r = resp("ok", vec![
            hit(1, "r1", "Alice enjoys violin.", ""),
            hit(2, "r2", "Alice enjoys climbing.", ""),
        ]);
        let cert = build_completeness_certificate(&r, "What are Alice's favorite hobbies?", "2026-01-10", &plan(crate::search::plan::QueryIntent::PreferenceInference));
        let ob = find(&cert, ObligationKind::MultiSourceBreadth, "open_world_enumeration");
        assert_eq!(ob.status, ObligationStatus::Unknown, "open-world enumeration honesty: {ob:?}");
        assert_ne!(cert.status, CompletenessStatus::Complete);
    }

    #[test]
    fn r1_isolated_actor_backfill_never_satisfies_one_token_clause() {
        // Exact R1 reproduction: multipart decomposition of "What do both
        // Alice and Bob enjoy?" yields a 1-token actor clause. The isolated
        // actor mention in Article B must bypass NOTHING — never cited in
        // clause_1, never corroborating multi_source_breadth.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice and Bob both enjoy painting and poetry.", ""),
            hit_article(2, "r2", "a2", "Alice transferred 6 Mb while testing the planned rollout.", ""),
        ]);
        let cert = build_completeness_certificate(&r, "What do both Alice and Bob enjoy?", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let breadth = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
        assert_eq!(breadth.status, ObligationStatus::Unknown, "backfill never corroborates: {breadth:?}");
        assert!(!breadth.supporting_citations.iter().any(|c| c.contains("r2")), "article B never in breadth citations: {:?}", breadth.supporting_citations);
        for ob in cert.obligations.iter().filter(|o| o.kind == ObligationKind::ClauseCoverage) {
            assert!(!ob.supporting_citations.iter().any(|c| c.contains("r2")), "article B never cited in {}: {:?}", ob.label, ob.supporting_citations);
        }
        assert_eq!(cert.status, CompletenessStatus::Partial, "never complete: {cert:?}");

        // Control: a genuine two-article split where each side carries real
        // query content corroborates and completes.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice enjoys painting.", ""),
            hit_article(2, "r2", "a2", "Bob enjoys painting.", ""),
        ]);
        let cert = build_completeness_certificate(&r, "What do both Alice and Bob enjoy?", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let breadth = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
        assert_eq!(breadth.status, ObligationStatus::Satisfied, "genuine split corroborates: {breadth:?}");
        assert_eq!(cert.status, CompletenessStatus::Complete, "{cert:?}");

        // Control: the two-hop adoption/settlement split stays satisfied.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice adopted the dog in March.", ""),
            hit_article(2, "r2", "a2", "The dog settled into the apartment.", ""),
        ]);
        let cert = build_completeness_certificate(&r, "Who adopted the dog and where did it settle?", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let breadth = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
        assert_eq!(breadth.status, ObligationStatus::Satisfied, "{breadth:?}");
        assert_eq!(cert.status, CompletenessStatus::Complete, "{cert:?}");
    }

    #[test]
    fn r2_exact_window_and_topic_relevance() {
        // Exact R2 reproduction: the in-window but zero-overlap train
        // passage is not evidence about Alice finishing anything, and the
        // relevant Alice passage is OUTSIDE the exact yesterday window —
        // Missing, never Complete.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice finished the database migration yesterday.", "2025-06-15"),
            hit_article(2, "r2", "a2", "The train was delayed.", "2026-01-10"),
        ]);
        let cert = build_completeness_certificate(&r, "What did Alice finish yesterday?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Missing, "out-of-window relevant evidence is Missing: {temporal:?}");
        assert_ne!(cert.status, CompletenessStatus::Complete);

        // The train passage dated exactly inside the window STILL does not
        // satisfy — zero topic overlap with {alic, finish}.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice finished the database migration yesterday.", "2025-06-15"),
            hit_article(2, "r2", "a2", "The train was delayed.", "2026-01-09"),
        ]);
        let cert = build_completeness_certificate(&r, "What did Alice finish yesterday?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Missing, "irrelevant in-window passage never satisfies: {temporal:?}");

        // Both passages inside the exact window: only the RELEVANT one is
        // cited — the train never rides the certificate.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice finished the database migration.", "2026-01-09"),
            hit_article(2, "r2", "a2", "The train was delayed.", "2026-01-09"),
        ]);
        let cert = build_completeness_certificate(&r, "What did Alice finish yesterday?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Satisfied, "{temporal:?}");
        assert!(temporal.supporting_citations.iter().any(|c| c.contains("r1")), "relevant passage cited: {:?}", temporal.supporting_citations);
        assert!(!temporal.supporting_citations.iter().any(|c| c.contains("r2")), "irrelevant passage never cited: {:?}", temporal.supporting_citations);
        assert_eq!(cert.dimensions.temporal_aligned, Some(true));

        // Padded-window regression guard: BEFORE R2 the Alice passage dated
        // 2026-01-10 (inside padding, outside exact) would falsely satisfy.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice finished the database migration.", "2026-01-10"),
        ]);
        let cert = build_completeness_certificate(&r, "What did Alice finish yesterday?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Missing, "padded-boundary evidence never satisfies the exact window: {temporal:?}");

        // Topic-free control: "what happened yesterday" has no topic terms,
        // so any in-window passage satisfies exactly as before.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "The train was delayed.", "2026-01-09"),
        ]);
        let cert = build_completeness_certificate(&r, "what happened yesterday", "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Satisfied, "topic-free temporal query unaffected: {temporal:?}");
    }

    #[test]
    fn r3_polite_and_imperative_enumeration_never_complete() {
        for query in [
            "Please list Alice's favorite hobbies",
            "Could you list Alice's hobbies?",
            "Can you please list all hobbies of Alice?",
            "Give me a list of Alice's favorite hobbies",
            "Please enumerate Alice's hobbies",
        ] {
            let r = resp("ok", vec![
                hit(1, "r1", "Alice enjoys violin and painting.", "2025-06-15"),
            ]);
            let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::PreferenceInference));
            assert_ne!(cert.status, CompletenessStatus::Complete, "{query} never complete: {cert:?}");
            let has_open_world = cert.obligations.iter().any(|o| o.detail.contains("open_world_enumeration") && matches!(o.status, ObligationStatus::Unknown | ObligationStatus::Missing));
            assert!(has_open_world, "{query} carries open-world enumeration honesty: {cert:?}");
        }
        // Negative control: the noun "list" in a plain lookup is no
        // enumeration — complete when everything else is satisfied.
        let r = resp("ok", vec![
            hit(1, "r1", "Alice left the shopping list on the kitchen counter.", "2025-06-15"),
        ]);
        let cert = build_completeness_certificate(&r, "Where did Alice leave the shopping list?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        let has_enum_obligation = cert.obligations.iter().any(|o| o.kind == ObligationKind::MultiSourceBreadth);
        assert!(!has_enum_obligation, "plain lookup carries no enumeration obligation: {cert:?}");
    }

    #[test]
    fn s2_one_token_unique_mention_never_substantive_for_richer_queries() {
        // Exact S2 reproduction: NO passage covers "alic" substantively —
        // Article A never mentions Alice, and Article B's isolated actor
        // mention is 1-token noise even though it is the ONLY passage
        // mentioning Alice at all (the R1 unique-term escape hatch is gone
        // for q_len >= 3).
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Bob and Carol both enjoy painting and poetry.", ""),
            hit_article(2, "r2", "a2", "Alice transferred 6 Mb while testing the planned rollout.", ""),
        ]);
        let cert = build_completeness_certificate(&r, "What do both Alice and Bob enjoy?", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let clause1 = cert.obligations.iter().find(|o| o.label == "clause_1").expect("clause_1 present");
        assert_eq!(clause1.status, ObligationStatus::Missing, "1-token actor mention never covers: {clause1:?}");
        let breadth = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
        assert_eq!(breadth.status, ObligationStatus::Unknown, "{breadth:?}");
        assert!(!breadth.supporting_citations.iter().any(|c| c.contains("r2")), "article B never corroborates: {:?}", breadth.supporting_citations);
        assert_eq!(cert.status, CompletenessStatus::Partial, "never complete: {cert:?}");

        // Control: the genuine split still completes.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice enjoys painting.", ""),
            hit_article(2, "r2", "a2", "Bob enjoys painting.", ""),
        ]);
        let cert = build_completeness_certificate(&r, "What do both Alice and Bob enjoy?", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        assert_eq!(cert.status, CompletenessStatus::Complete, "{cert:?}");
    }

    #[test]
    fn s3_strict_actor_and_action_temporal_relevance() {
        // Exact S3 reproduction: partial-overlap passages — actor without
        // action, action without actor — never pose as temporal evidence.
        for article_b in [
            "Alice transferred 6 Mb while testing the planned rollout.",
            "Bob finished the marathon.",
        ] {
            let r = resp("ok", vec![
                hit_article(1, "r1", "a1", "Alice finished the database migration yesterday.", "2025-06-15"),
                hit_article(2, "r2", "a2", article_b, "2026-01-09"),
            ]);
            let cert = build_completeness_certificate(&r, "What did Alice finish yesterday?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
            let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
            assert_eq!(temporal.status, ObligationStatus::Missing, "{article_b:?} never satisfies: {temporal:?}");
            assert_ne!(cert.status, CompletenessStatus::Complete);
        }
        // Control: full actor+action overlap inside the exact window.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice finished the database migration.", "2026-01-09"),
        ]);
        let cert = build_completeness_certificate(&r, "What did Alice finish yesterday?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Satisfied, "{temporal:?}");
        assert_eq!(cert.status, CompletenessStatus::Complete, "{cert:?}");
    }

    #[test]
    fn s6_grammatical_enumeration_frames_never_complete() {
        for query in [
            "Show all of Alice's favorite hobbies",
            "Name all Alice's favorite hobbies",
            "Please briefly list Alice's favorite hobbies",
        ] {
            let r = resp("ok", vec![
                hit(1, "r1", "Alice enjoys violin and painting.", "2025-06-15"),
            ]);
            let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::PreferenceInference));
            assert_ne!(cert.status, CompletenessStatus::Complete, "{query} never complete: {cert:?}");
            assert!(cert.obligations.iter().any(|o| o.label == "open_world_enumeration"), "{query} carries the obligation: {cert:?}");
        }
        // Negative controls carry no enumeration obligation at all.
        for query in [
            "Where did Alice leave the shopping list?",
            "Did Alice finish the grocery list?",
            "Where is Alice's reading list stored?",
        ] {
            let r = resp("ok", vec![
                hit(1, "r1", "Alice left the shopping list on the counter.", "2025-06-15"),
            ]);
            let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
            assert!(!cert.obligations.iter().any(|o| o.label == "open_world_enumeration" || o.label == "multi_source_breadth"), "{query}: no enumeration obligation: {cert:?}");
        }
    }

    #[test]
    fn s4_strict_range_boundaries_in_certification() {
        // "Before yesterday": Jan 9 is INSIDE the excluded boundary day.
        let r = resp("ok", vec![hit(1, "r1", "The audit finished.", "2026-01-09")]);
        let cert = build_completeness_certificate(&r, "what happened before yesterday", "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Missing, "jan 9 excluded from before-yesterday: {cert:?}");
        let r = resp("ok", vec![hit(1, "r1", "The audit finished.", "2026-01-08")]);
        let cert = build_completeness_certificate(&r, "what happened before yesterday", "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Satisfied, "jan 8 eligible: {cert:?}");

        // "Since yesterday": Jan 10 (as_of) eligible, Jan 8 excluded.
        let r = resp("ok", vec![hit(1, "r1", "The audit finished.", "2026-01-10")]);
        let cert = build_completeness_certificate(&r, "what happened since yesterday", "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Satisfied, "jan 10 inside since-window: {cert:?}");
        let r = resp("ok", vec![hit(1, "r1", "The audit finished.", "2026-01-08")]);
        let cert = build_completeness_certificate(&r, "what happened since yesterday", "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Missing, "jan 8 before since-window: {cert:?}");

        // Exact-date connectives shift identically.
        let r = resp("ok", vec![hit(1, "r1", "The audit finished.", "2026-01-09")]);
        let cert = build_completeness_certificate(&r, "what happened before 2026-01-09", "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Missing, "boundary day excluded: {cert:?}");
        let r = resp("ok", vec![hit(1, "r1", "The audit finished.", "2026-01-08")]);
        let cert = build_completeness_certificate(&r, "what happened before 2026-01-09", "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Satisfied, "{cert:?}");
        let r = resp("ok", vec![hit(1, "r1", "The audit finished.", "2026-01-09")]);
        let cert = build_completeness_certificate(&r, "what happened after 2026-01-09", "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Missing, "boundary day excluded after: {cert:?}");
        let r = resp("ok", vec![hit(1, "r1", "The audit finished.", "2026-01-10")]);
        let cert = build_completeness_certificate(&r, "what happened after 2026-01-09", "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
        assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Satisfied, "{cert:?}");

        // Closed ranges: inside eligible, outside missing.
        for query in ["what happened between june 1 and june 30", "what happened between june 1, 2025 and june 30, 2025"] {
            let r = resp("ok", vec![hit(1, "r1", "The audit finished.", "2025-06-15")]);
            let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
            assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Satisfied, "{query} in-range: {cert:?}");
            let r = resp("ok", vec![hit(1, "r1", "The audit finished.", "2025-07-05")]);
            let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::Temporal));
            assert_eq!(find(&cert, ObligationKind::TemporalWindow, "temporal_window").status, ObligationStatus::Missing, "{query} out-of-range: {cert:?}");
        }
    }

    #[test]
    fn s4_unresolved_temporal_never_drops_to_complete() {
        // "last weekend" is a temporal cue the exact resolver does not
        // ground — the obligation surfaces as Unknown with passages, never
        // silently vanishing into a complete certificate.
        let r = resp("ok", vec![hit(1, "r1", "Alice painted the fence.", "2025-06-15")]);
        let cert = build_completeness_certificate(&r, "What did Alice do last weekend?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert!(matches!(temporal.status, ObligationStatus::Unknown | ObligationStatus::Missing), "unresolved cue surfaces: {temporal:?}");
        assert!(temporal.detail.contains("unresolved_temporal_constraint"), "{temporal:?}");
        assert_ne!(cert.status, CompletenessStatus::Complete, "never complete with unresolved temporal: {cert:?}");

        // Empty responses are Missing, not Unknown.
        let r = resp("insufficient_context", vec![]);
        let cert = build_completeness_certificate(&r, "What did Alice do last weekend?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Missing, "{temporal:?}");
    }

    #[test]
    fn t6_softener_cued_list_queries_carry_enumeration_obligation() {
        // T6 certificate level: "kindly"/"just"-cued enumeration requests
        // must surface the open-world enumeration obligation — never a
        // silent Complete.
        for query in [
            "Kindly list Alice's favorite hobbies",
            "Just list Alice's favorite hobbies",
            "Please briefly list Alice's favorite hobbies",
        ] {
            let r = resp("ok", vec![hit(1, "r1", "Alice enjoys painting.", "2025-06-15")]);
            // PreferenceInference intent: the enumeration obligation must
            // arise from `structural_enumeration` end-to-end — a ListOrCount
            // router intent would short-circuit the detection this test
            // exists to pin.
            let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::PreferenceInference));
            let enumeration = find(&cert, ObligationKind::MultiSourceBreadth, "open_world_enumeration");
            assert!(matches!(enumeration.status, ObligationStatus::Unknown | ObligationStatus::Missing), "T6 enumeration obligation surfaces for {query:?}: {cert:?}");
            assert_ne!(cert.status, CompletenessStatus::Complete, "T6 {query:?} never complete: {cert:?}");
        }
    }

    #[test]
    fn t5_invalid_and_unresolved_ranges_surface_unknown_never_complete() {
        // T5: inverted explicit ranges, half-temporal ranges and invalid
        // calendar dates all veto the strict parse — the certificate must
        // carry temporal_window = Unknown (or Missing on empty responses)
        // and NEVER reach Complete.
        let p = plan(crate::search::plan::QueryIntent::Single);
        for query in [
            "from 2025-06-30 to 2025-06-01",
            "June 30 2025 to June 1 2025",
            "Between June 2025 and last weekend",
            "February 31 2025 to March 10 2025",
            "what changed on 2025-02-31",
            "from 2025-02-32 to 2025-03-10",
            "from 2025-13-01 to 2025-03-10",
            "What happened June 30 2025 to June 1 2025?",
        ] {
            let r = resp("ok", vec![hit(1, "r1", "Alice painted the fence.", "2025-06-15")]);
            let cert = build_completeness_certificate(&r, query, "2026-01-10", &p);
            let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
            assert!(matches!(temporal.status, ObligationStatus::Unknown | ObligationStatus::Missing), "T5 {query:?} surfaces unresolved: {temporal:?}");
            assert_ne!(cert.status, CompletenessStatus::Complete, "T5 {query:?} never complete: {cert:?}");
        }
    }

    #[test]
    fn t4a_predicate_bound_clauses_transfer_never_corroborates() {
        // 4A: "What do both Alice and Bob enjoy?" — the transfer passage
        // shares both actors but neither augmented clause's predicate, so
        // it covers NOTHING and never corroborates.
        let query = "What do both Alice and Bob enjoy?";
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice and Bob transferred 6 Mb.", "2025-06-15"),
        ]);
        let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        assert_ne!(cert.status, CompletenessStatus::Complete, "transfer-only is never complete: {cert:?}");
        for label in ["clause_1", "clause_2"] {
            let c = find(&cert, ObligationKind::ClauseCoverage, label);
            assert_eq!(c.status, ObligationStatus::Missing, "transfer covers neither augmented clause: {c:?}");
            assert!(!c.supporting_citations.iter().any(|x| x.contains("r1")), "transfer citation never rides clause coverage");
        }
        // Alongside a genuine enjoy-painting passage the transfer passage
        // STILL never corroborates anything.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice and Bob transferred 6 Mb.", "2025-06-15"),
            hit_article(2, "r2", "a2", "Alice and Bob both enjoy painting.", "2025-06-16"),
        ]);
        let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        assert_ne!(cert.status, CompletenessStatus::Complete, "never complete: {cert:?}");
        for o in &cert.obligations {
            // Acceptance/conflict bookkeeping cites the whole response by
            // construction; corroboration means the evidence-bearing
            // obligations — clause coverage, temporal alignment, breadth.
            if matches!(o.kind, ObligationKind::ClauseCoverage | ObligationKind::TemporalWindow | ObligationKind::MultiSourceBreadth) {
                assert!(!o.supporting_citations.iter().any(|x| x.contains("r1")), "transfer citation never corroborates evidence obligations: {o:?}");
            }
        }
    }

    #[test]
    fn t4b_actor_bound_temporal_relevance_requires_alice() {
        // 4B: "Did Alice finish the audit yesterday?" — the Bob-audit
        // passage shares finish+audit but never the asked actor, and the
        // three-term topic set requires ALL terms present.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Bob finished the audit yesterday.", "2026-01-09"),
        ]);
        let cert = build_completeness_certificate(&r, "Did Alice finish the audit yesterday?", "2026-01-10", &plan(crate::search::plan::QueryIntent::Single));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Missing, "Bob's audit is not evidence about Alice: {temporal:?}");
        assert_ne!(cert.status, CompletenessStatus::Complete, "{cert:?}");
        assert_eq!(cert.status, CompletenessStatus::Partial, "partial, never complete: {cert:?}");
    }

    #[test]
    fn t4c_shared_predicate_binding_and_per_clause_temporal() {
        // 4C: swimming-together + Bob's audit — clause_1 (alic+finish) is
        // uncovered, temporal alignment fails, breadth stays Unknown.
        let query = "What did both Alice and Bob finish yesterday?";
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice and Bob went swimming yesterday.", "2026-01-09"),
            hit_article(2, "r2", "a2", "Bob finished the audit yesterday.", "2026-01-09"),
        ]);
        let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let c1 = find(&cert, ObligationKind::ClauseCoverage, "clause_1");
        assert_eq!(c1.status, ObligationStatus::Missing, "no passage has alic+finish: {c1:?}");
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Missing, "{temporal:?}");
        let breadth = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
        assert_eq!(breadth.status, ObligationStatus::Unknown, "only one qualifying source: {breadth:?}");
        assert_ne!(cert.status, CompletenessStatus::Complete, "{cert:?}");

        // Positive control: genuine two-article split, both in-window.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice finished the audit.", "2026-01-09"),
            hit_article(2, "r2", "a2", "Bob finished the audit.", "2026-01-09"),
        ]);
        let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        assert_eq!(cert.status, CompletenessStatus::Complete, "genuine split completes: {cert:?}");
    }

    #[test]
    fn t4a_positive_control_enjoy_split_completes() {
        // Positive control: "Alice enjoys painting" + "Bob enjoys painting"
        // cover both augmented clauses independently.
        let query = "What do both Alice and Bob enjoy?";
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice enjoys painting.", "2025-06-15"),
            hit_article(2, "r2", "a2", "Bob enjoys painting.", "2025-06-16"),
        ]);
        let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let c1 = find(&cert, ObligationKind::ClauseCoverage, "clause_1");
        let c2 = find(&cert, ObligationKind::ClauseCoverage, "clause_2");
        assert_eq!(c1.status, ObligationStatus::Satisfied, "alic+enjoy covered: {c1:?}");
        assert_eq!(c2.status, ObligationStatus::Satisfied, "bob+enjoy covered: {c2:?}");
    }

    #[test]
    fn s5_per_clause_temporal_alignment() {
        // Exact S5 reproduction: the Alice clause is out-of-window even
        // though the Bob clause is inside — one clause can never carry the
        // other's temporal slice.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice finished the audit yesterday.", "2025-06-15"),
            hit_article(2, "r2", "a2", "Bob finished the audit yesterday.", "2026-01-09"),
        ]);
        let cert = build_completeness_certificate(&r, "What did both Alice and Bob finish yesterday?", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Missing, "out-of-window clause fails the obligation: {temporal:?}");
        assert_ne!(cert.status, CompletenessStatus::Complete);

        // Control: BOTH clauses covered inside the exact window.
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice finished the audit.", "2026-01-09"),
            hit_article(2, "r2", "a2", "Bob finished the audit.", "2026-01-09"),
        ]);
        let cert = build_completeness_certificate(&r, "What did both Alice and Bob finish yesterday?", "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Satisfied, "{temporal:?}");
        assert!(temporal.supporting_citations.iter().any(|c| c.contains("r1")) && temporal.supporting_citations.iter().any(|c| c.contains("r2")), "both cited: {:?}", temporal.supporting_citations);
    }

    #[test]
    fn f2_temporal_plus_enumeration_carries_both_obligations() {
        // "List all the favorite restaurants Alice and Bob visited last
        // year" is temporal AND enumerating AND multi-hop at once — the
        // certificate carries BOTH the temporal_window obligation and the
        // open-world enumeration obligation, and is never Complete.
        let query = "List all the favorite restaurants Alice and Bob visited last year";
        let r = resp("ok", vec![
            hit_article(1, "r1", "a1", "Alice and Bob visited Chez Panisse.", "2025-06-15"),
            hit_article(2, "r2", "a2", "Bob loved the tasting menu at Alinea.", "2025-09-02"),
        ]);
        let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::MultiHop));
        let temporal = find(&cert, ObligationKind::TemporalWindow, "temporal_window");
        assert_eq!(temporal.status, ObligationStatus::Satisfied, "in-window occurred_at evidence: {temporal:?}");
        let enumeration = find(&cert, ObligationKind::MultiSourceBreadth, "open_world_enumeration");
        assert_eq!(enumeration.status, ObligationStatus::Unknown, "{enumeration:?}");
        assert_ne!(cert.status, CompletenessStatus::Complete, "temporal + enumeration never falsely complete: {cert:?}");
    }

    #[test]
    fn f2_plain_list_queries_never_complete() {
        // The reviewer's exact probes: plain list-shaped questions are
        // open-world Partial even with perfectly good accepted passages.
        for query in ["List Alice hobbies", "What are Alice's hobbies?"] {
            let r = resp("ok", vec![
                hit(1, "r1", "Alice enjoys violin and painting.", "2025-06-15"),
            ]);
            let cert = build_completeness_certificate(&r, query, "2026-01-10", &plan(crate::search::plan::QueryIntent::ListOrCount));
            let ob = find(&cert, ObligationKind::MultiSourceBreadth, "open_world_enumeration");
            assert_eq!(ob.status, ObligationStatus::Unknown, "{query}: {ob:?}");
            assert!(ob.detail.contains("open_world_enumeration"), "{query}: {ob:?}");
            assert_ne!(cert.status, CompletenessStatus::Complete, "{query} never complete: {cert:?}");
        }
    }

}
