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
fn qualifying_supporting_passages<'p>(resp: &'p SearchResponse, query: &str) -> Vec<&'p crate::types::PassageHit> {
    // Multipart clause support: covering any clause is genuine support.
    if let Some(mp) = crate::search::multipart::detect(query) {
        if mp.clauses.len() >= 2 {
            return resp
                .passages
                .iter()
                .filter(|p| {
                    let tokens = stemmed_tokens(&p.text);
                    mp.clauses.iter().any(|clause| clause.iter().all(|t| tokens.contains(t)))
                })
                .collect();
        }
    }
    let q_terms: std::collections::HashSet<String> = crate::search::query_terms(query).into_iter().collect();
    if q_terms.is_empty() {
        return vec![];
    }
    let passage_tokens: Vec<std::collections::HashSet<String>> = resp.passages.iter().map(|p| stemmed_tokens(&p.text)).collect();
    let coverage: Vec<std::collections::HashSet<String>> = resp
        .passages
        .iter()
        .enumerate()
        .map(|(i, _)| q_terms.iter().filter(|t| passage_tokens[i].contains(*t)).cloned().collect())
        .collect();
    let counts: Vec<usize> = coverage.iter().map(|c| c.len()).collect();
    resp.passages
        .iter()
        .enumerate()
        .filter(|(i, _)| {
            let covered = &coverage[*i];
            if covered.is_empty() {
                return false;
            }
            if q_terms.len() <= 1 {
                return true;
            }
            // Majority coverage: at least two terms and at least half the query.
            if covered.len() >= 2 && covered.len() * 2 >= q_terms.len() {
                return true;
            }
            // Genuine complementary hop: covers a term no strictly
            // higher-coverage passage covers.
            if covered.len() >= 2 {
                let has_unique_term = covered.iter().any(|t| {
                    !coverage.iter().enumerate().any(|(j, other)| {
                        counts[j] > counts[*i] && other.contains(t)
                    })
                });
                if has_unique_term {
                    return true;
                }
            }
            // Two-term split hop: covers one side of a two-term query that
            // no other passage covers at all.
            if q_terms.len() == 2 {
                let split_term = covered.iter().any(|t| {
                    !coverage.iter().enumerate().any(|(j, other)| j != *i && other.contains(t))
                });
                if split_term {
                    return true;
                }
            }
            false
        })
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
pub fn build_completeness_certificate(
    resp: &SearchResponse,
    query: &str,
    as_of: &str,
    plan: &crate::search::plan::QueryPlan,
) -> CompletenessCertificate {
    let passage_citations: Vec<String> = resp.passages.iter().map(|p| p.citation.clone()).collect();
    let mut obligations = Vec::new();
    let mut temporal_aligned: Option<bool> = None;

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
    if let Some(mp) = crate::search::multipart::detect(query) {
        if mp.clauses.len() >= 2 {
            let passage_tokens: Vec<std::collections::HashSet<String>> =
                resp.passages.iter().map(|p| stemmed_tokens(&p.text)).collect();
            for (idx, clause_terms) in mp.clauses.iter().enumerate() {
                let label = format!("clause_{}", idx + 1);
                let mut covering: Vec<String> = Vec::new();
                for (p, tokens) in resp.passages.iter().zip(passage_tokens.iter()) {
                    if clause_terms.iter().all(|t| tokens.contains(t)) {
                        covering.push(p.citation.clone());
                    }
                }
                if covering.is_empty() {
                    obligations.push(obligation(
                        ObligationKind::ClauseCoverage,
                        &label,
                        ObligationStatus::Missing,
                        vec![],
                        format!("no returned passage covers every distinctive term of {label} ({})", clause_terms.join(", ")),
                    ));
                } else {
                    let detail = format!("{} passage(s) cover every distinctive term of {label}", covering.len());
                    obligations.push(obligation(ObligationKind::ClauseCoverage, &label, ObligationStatus::Satisfied, covering, detail));
                }
            }
        }
    }

    // 4. temporal_window — when the query resolves to an explicit or
    // as_of-relative window. In-window occurred_at evidence satisfies;
    // exclusively undated evidence is honestly Unknown; anything else Missing.
    if let Some(window) = crate::temporal::parse_temporal_query_as_of(query, as_of) {
        let in_window: Vec<String> = resp
            .passages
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
                format!("passage occurred_at inside window {}..={}", window.start, window.end),
            ));
        } else if !resp.passages.is_empty() && resp.passages.iter().all(|p| p.occurred_at.trim().is_empty()) {
            temporal_aligned = None;
            obligations.push(obligation(
                ObligationKind::TemporalWindow,
                "temporal_window",
                ObligationStatus::Unknown,
                vec![],
                "returned passages carry no occurred_at date".to_string(),
            ));
        } else {
            temporal_aligned = Some(false);
            obligations.push(obligation(
                ObligationKind::TemporalWindow,
                "temporal_window",
                ObligationStatus::Missing,
                vec![],
                format!("no returned passage occurred_at falls inside window {}..={}", window.start, window.end),
            ));
        }
    }

    // 5. Evidence-requirement breadth obligations (F2): multi-hop synthesis
    // needs corroborating independent sources; open-world enumeration can
    // never be closed-world certified from passage recall alone. The two
    // signals are orthogonal — a query can be both at once.
    let req = crate::search::plan::evidence_requirements(query, plan);

    // F5 support-gated corroboration for multi-hop requirements: not every
    // returned revision counts — only qualifying SUPPORTING passages, and
    // independent sources are article-level identities so two revisions of
    // the same document count as one source.
    if req.multi_hop {
        let qualifying = qualifying_supporting_passages(resp, query);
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
    // exhaustive census. When the query ALSO multi-hops, this is a separate
    // explicitly-labeled obligation; otherwise it IS the breadth obligation
    // (backward-compatible label and semantics for pure ListOrCount and
    // preference+enumeration questions).
    if req.enumeration {
        let label = if req.multi_hop { "open_world_enumeration" } else { "multi_source_breadth" };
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
        let ob = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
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
        let ob = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
        assert_eq!(ob.status, ObligationStatus::Unknown, "open-world enumeration honesty: {ob:?}");
        assert_ne!(cert.status, CompletenessStatus::Complete);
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
            let ob = find(&cert, ObligationKind::MultiSourceBreadth, "multi_source_breadth");
            assert_eq!(ob.status, ObligationStatus::Unknown, "{query}: {ob:?}");
            assert!(ob.detail.contains("open_world_enumeration"), "{query}: {ob:?}");
            assert_ne!(cert.status, CompletenessStatus::Complete, "{query} never complete: {cert:?}");
        }
    }

}
