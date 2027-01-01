//! Evidence-sufficiency acceptance: given the selected passages, decide whether
//! they can support an answer or the system must abstain. This module is the
//! measurement surface for issue #163. The decision is traceable: every rule
//! records the sentence span it relied on, so a reviewer can inspect exactly
//! why the pipeline said "ok" or "insufficient_context".
//!
//! Two experimental rules live behind config flags, default off (the off state
//! reproduces the revised v2 reference behavior exactly):
//!   quantity_binding  — experiment A: quantities must be attached to the
//!                       measured property in the same sentence; digits and
//!                       number words count; years and version tokens do not.
//!   transition_check  — experiment B: state/transition questions need
//!                       cue-class, polarity and environment compatible evidence.

pub mod guards;
pub mod binding;
mod coverage;
mod evidence;
#[cfg(test)]
mod tests;

pub use guards::*;
pub use binding::*;
pub(crate) use coverage::*;
pub(crate) use evidence::*;


#[derive(Debug, Clone, Default)]
pub struct AcceptanceTrace {
    pub decision: String,
    pub reasons: Vec<String>,
    pub quantity_mentions: Vec<QuantityMention>,
    pub state_spans: Vec<StateSpan>,
    pub qa_margin: Option<f32>,
    pub qa_span: String,
    /// Per-passage verifier detail: (passage_id, margin, null_score, span_score, span).
    pub qa_verdicts: Vec<(String, f32, f32, f32, String)>,
}


pub struct DecideInput<'a> {
    pub query: &'a str,
    /// Distinct stemmed content terms of the query.
    pub terms: &'a [String],
    /// Stemmed subject terms (article titles) mentioned in the query — excluded
    /// from measured-property binding because they name the subject, not the
    /// measured thing.
    pub subject_terms: &'a std::collections::BTreeSet<String>,
    /// Selected passages: id, verbatim text, section heading, stemmed index tokens.
    pub passages: &'a [(String, String, String, Vec<String>)],
    pub idf_union_coverage: f64,
    pub union_coverage: f64,
    pub top_coverage: f64,
    pub min_idf_union_coverage: f64,
    pub min_union_coverage: f64,
    pub min_top_coverage: f64,
    pub quantity_question: bool,
    pub quantity_unit_missing: bool,
    pub any_numeric_token: bool,
    pub quantity_binding: bool,
    /// M2: at least one selected passage entered the pool through dense
    /// embedding recall — enables the semantic coverage override.
    pub dense_support: bool,
    pub transition_check: bool,
    /// Experiment C: proposition-level verdicts. Negated compatible evidence
    /// contradicts and can settle a yes/no question with an explicit negative.
    pub proposition_check: bool,
    /// Experiment D: dated-entry context chain — headings plus unambiguous
    /// antecedents augment continuation sentences.
    pub context_chain: bool,
    /// Experiment E (issue #169): positive support must be action-exact or a
    /// justified equivalent for the same subject and scope.
    pub action_check: bool,
    /// Soft conversational wide reads deliver selected passages regardless
    /// of verifier abstention, so the expensive extractive verifier is skipped
    /// there. Strict reads and all frozen top_k <= 3 reads keep it enabled.
    pub skip_qa_verifier: bool,
    /// L4 multihop chain evidence: passage ids the truth pipeline connected
    /// to a query seed entity — structured bridges plus the seeds' direct
    /// grounding. Present ONLY when the adaptive ladder re-evaluated at L4
    /// with a non-empty structured context; `None` everywhere else. When
    /// present, an extractive verdict resting on a passage outside this set
    /// is chain-inconsistent: a multi-hop question's answer must come from
    /// evidence the chain actually reaches, never from an unrelated passage
    /// that merely shares surface tokens with the query.
    pub chain_evidence: Option<&'a std::collections::HashSet<String>>,
    /// M2 phase 2: wider retrieval-pool context passages scanned ONLY by the
    /// epistemic guards — disqualifying evidence ("undecided", "exempt",
    /// "rejected") is decision-relevant wherever it surfaces in the pool,
    /// even when it is not among the selected answer passages. Never used
    /// for positive coverage or quantity binding.
    pub pool_context: &'a [(String, String, String, Vec<String>)],
}


pub fn decide(input: &DecideInput) -> AcceptanceTrace {
    let mut trace = AcceptanceTrace::default();
    let qenv_stems = query_env_stems(input.query);

    // ---- coverage gates, unchanged from the revised v2 reference ------------
    if input.idf_union_coverage < input.min_idf_union_coverage {
        trace.reasons.push(format!(
            "idf-union-coverage {:.3} below threshold {:.3}",
            input.idf_union_coverage, input.min_idf_union_coverage
        ));
    }
    if input.union_coverage < input.min_union_coverage {
        trace.reasons.push(format!(
            "union-coverage {:.3} below threshold {:.3}",
            input.union_coverage, input.min_union_coverage
        ));
    }
    if input.top_coverage < input.min_top_coverage {
        trace.reasons.push(format!(
            "top-coverage {:.3} below threshold {:.3}",
            input.top_coverage, input.min_top_coverage
        ));
    }


    check_quantity(input, &mut trace);
    check_requested_unit(input, &mut trace);
    check_exact_date(input, &mut trace);
    check_future_tense_date(input, &mut trace);
    check_past_tense_occurrence(input, &mut trace);
    verify_qa_extractive(input, &mut trace);
    check_transition(input, &mut trace, &qenv_stems);
    let epistemic_block = check_epistemic_guards(input, &mut trace);
    apply_semantic_coverage_override(input, &mut trace, epistemic_block);

    trace.decision = if trace.reasons.is_empty() {
        "ok".to_string()
    } else {
        "insufficient_context".to_string()
    };
    trace
}
