//! Unified selection state and per-phase admission policy.
//!
//! All seven selection phases (`MultipartClause`, `DirectGrounding`,
//! `BridgeReservation`, `ChainCompletion`, `RankedFill`, `ComplementaryFill`,
//! `Backfill`) flow through [`SelectionState::try_admit`] so Jaccard dedup,
//! claim-identity exemption, revision diversity capping, and term-coverage
//! updates have one authoritative implementation.

use std::collections::{BTreeSet, HashMap};

use super::select::StructuredBridgeContext;
use super::{token_jaccard, CorpusView};

/// Selection phase governing dedup, diversity-cap, and coverage policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectionPhase {
    MultipartClause,
    DirectGrounding,
    BridgeReservation,
    ChainCompletion,
    RankedFill,
    ComplementaryFill,
    Backfill,
}

impl SelectionPhase {
    fn uses_greedy_dedup(self) -> bool {
        matches!(
            self,
            Self::MultipartClause
                | Self::DirectGrounding
                | Self::BridgeReservation
                | Self::ChainCompletion
                | Self::RankedFill
        )
    }

    fn enforces_diversity_cap(self) -> bool {
        self.uses_greedy_dedup()
    }

    fn records_coverage(self) -> bool {
        self.uses_greedy_dedup()
    }
}

/// Authoritative mutable state for one candidate-selection pass.
pub(crate) struct SelectionState<'a> {
    view: &'a CorpusView,
    candidate_texts: &'a [(String, Vec<String>, String)],
    terms: &'a [String],
    structured: Option<&'a StructuredBridgeContext>,
    selected: Vec<usize>,
    rev_counts: HashMap<String, usize>,
    covered: BTreeSet<String>,
    want: usize,
    diversity_mode: bool,
    max_per_rev: usize,
}

impl<'a> SelectionState<'a> {
    pub(crate) fn new(
        view: &'a CorpusView,
        candidate_texts: &'a [(String, Vec<String>, String)],
        terms: &'a [String],
        structured: Option<&'a StructuredBridgeContext>,
        want: usize,
        diversity_mode: bool,
        max_per_rev: usize,
    ) -> Self {
        Self {
            view,
            candidate_texts,
            terms,
            structured,
            selected: Vec::new(),
            rev_counts: HashMap::new(),
            covered: BTreeSet::new(),
            want,
            diversity_mode,
            max_per_rev,
        }
    }

    pub(crate) fn selected(&self) -> &[usize] {
        &self.selected
    }

    pub(crate) fn into_selected(self) -> Vec<usize> {
        self.selected
    }

    pub(crate) fn is_selected(&self, idx: usize) -> bool {
        self.selected.contains(&idx)
    }

    pub(crate) fn has_room(&self, cap: usize) -> bool {
        self.selected.len() < cap
    }

    pub(crate) fn want(&self) -> usize {
        self.want
    }

    pub(crate) fn diversity_mode(&self) -> bool {
        self.diversity_mode
    }

    pub(crate) fn max_per_rev(&self) -> usize {
        self.max_per_rev
    }

    pub(crate) fn rev_counts_clone(&self) -> HashMap<String, usize> {
        self.rev_counts.clone()
    }

    pub(crate) fn is_covered(&self, term: &str) -> bool {
        self.covered.contains(term)
    }

    pub(crate) fn term_present(&self, idx: usize, term: &str) -> bool {
        self.candidate_texts[idx].1.iter().any(|tok| tok == term)
    }

    pub(crate) fn tokens_of(&self, idx: usize) -> &[String] {
        &self.candidate_texts[idx].1
    }

    /// Distinct truth-resolved structured claims are never redundant evidence:
    /// two structured-bridge candidates whose provenance represents distinct
    /// claims survive template-driven Jaccard >= 0.7 overlap. Greedy bypass
    /// fires only when L4 bridge discovery actually admitted at least one
    /// passage of the pair so co-resident `l3_top[..3]` pairs retain legacy
    /// L3 greedy ordering bit-identically.
    fn both_structured(&self, a: usize, b: usize) -> bool {
        let Some(ctx) = self.structured else { return false };
        let (Some(ma), Some(mb)) = (
            ctx.bridges.get(&self.view.candidates[a].passage_id),
            ctx.bridges.get(&self.view.candidates[b].passage_id),
        ) else {
            return false;
        };
        (ma.admitted || mb.admitted)
            && (ma.seed_entity_id != mb.seed_entity_id
                || ma.conflicted
                || mb.conflicted
                || ma.hop_depth != mb.hop_depth
                || ma.claim_signatures != mb.claim_signatures)
    }

    /// True when both passages are non-conflicted chain evidence for the exact
    /// same seed, hop depth, and claim signature set (M6 duplicate suppression
    /// during backfill).
    fn same_claim_bridge_dup(&self, a: usize, b: usize) -> bool {
        let Some(ctx) = self.structured else { return false };
        let (Some(ma), Some(mb)) = (
            ctx.bridges.get(&self.view.candidates[a].passage_id),
            ctx.bridges.get(&self.view.candidates[b].passage_id),
        ) else {
            return false;
        };
        !ma.conflicted
            && !mb.conflicted
            && ma.seed_entity_id == mb.seed_entity_id
            && ma.hop_depth == mb.hop_depth
            && ma.claim_signatures == mb.claim_signatures
    }

    fn passes_dedup(&self, idx: usize, phase: SelectionPhase) -> bool {
        if phase.uses_greedy_dedup() {
            return !self.selected.iter().any(|&sel| {
                token_jaccard(&self.candidate_texts[sel].1, &self.candidate_texts[idx].1) >= 0.7
                    && !self.both_structured(sel, idx)
            });
        }
        if phase == SelectionPhase::Backfill && self.structured.is_some() {
            return !self.selected.iter().any(|&sel| {
                token_jaccard(&self.candidate_texts[sel].1, &self.candidate_texts[idx].1) >= 0.7
                    && self.same_claim_bridge_dup(sel, idx)
            });
        }
        true
    }

    fn passes_diversity(&self, idx: usize, phase: SelectionPhase) -> bool {
        if !self.diversity_mode || !phase.enforces_diversity_cap() {
            return true;
        }
        let rev = &self.view.candidates[idx].revision;
        self.rev_counts.get(rev).copied().unwrap_or(0) < self.max_per_rev
    }

    /// Read-only eligibility check matching [`try_admit`] without mutating state.
    pub(crate) fn can_admit(&self, idx: usize, phase: SelectionPhase) -> bool {
        !self.is_selected(idx)
            && self.passes_dedup(idx, phase)
            && self.passes_diversity(idx, phase)
    }

    /// Admit `idx` under `phase`'s explicit dedup, diversity-cap, and coverage
    /// policy. Returns `true` when admitted.
    pub(crate) fn try_admit(&mut self, idx: usize, phase: SelectionPhase) -> bool {
        if self.is_selected(idx) || !self.passes_dedup(idx, phase) {
            return false;
        }
        if self.diversity_mode && phase.enforces_diversity_cap() {
            let rev = &self.view.candidates[idx].revision;
            if !super::recall::rev_cap_admits(&mut self.rev_counts, rev, self.max_per_rev) {
                return false;
            }
        }
        if phase.records_coverage() {
            for t in self.terms {
                if self.term_present(idx, t) {
                    self.covered.insert(t.clone());
                }
            }
        }
        self.selected.push(idx);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::plan::{IntentWeights, QueryIntent, QueryPlan};
    use crate::search::select::StructuredBridgeMeta;
    use crate::search::CandidateRow;

    fn cand(pid: &str, rev: &str, text: &str) -> CandidateRow {
        CandidateRow {
            passage_id: pid.into(),
            score: 1.0,
            index_text: text.into(),
            article_id: "art".into(),
            revision: rev.into(),
            section: String::new(),
            text: text.into(),
            title: "t".into(),
            dense_rank: None,
            occurred_at: String::new(),
            source_type: String::new(),
            author: String::new(),
            claim_key: String::new(),
            authority: 0,
            ancestors: std::collections::HashSet::new(),
            lexically_matched: true,
            bm_rank: 0,
            scope: String::new(),
            effective_from: String::new(),
            effective_until: String::new(),
        }
    }

    fn view_of(rows: Vec<CandidateRow>) -> CorpusView {
        CorpusView {
            candidates: rows,
            sources: vec![],
            df: HashMap::new(),
            npass: 1,
            plan: QueryPlan {
                intent: QueryIntent::Single,
                expanded_recall: false,
                intent_weights: IntentWeights::default(),
            },
            funnel: None,
        }
    }

    fn texts_of(view: &CorpusView) -> Vec<(String, Vec<String>, String)> {
        view.candidates
            .iter()
            .map(|c| {
                (
                    c.passage_id.clone(),
                    c.index_text.split_whitespace().map(String::from).collect(),
                    c.article_id.clone(),
                )
            })
            .collect()
    }

    fn meta(seed: &str, depth: u8, admitted: bool, claim: &str) -> StructuredBridgeMeta {
        StructuredBridgeMeta {
            seed_entity_id: seed.into(),
            hop_depth: depth,
            priority: 1,
            conflicted: false,
            chain_root: false,
            admitted,
            claim_signatures: BTreeSet::from([claim.into()]),
            conflict_groups: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn phase_policy_distinguishes_greedy_complementary_and_backfill() {
        let view = view_of(vec![
            cand("p1#1", "r1", "alpha beta gamma delta"),
            cand("p2#1", "r1", "alpha beta gamma delta"),
            cand("p3#1", "r2", "alpha beta gamma delta"),
        ]);
        let texts = texts_of(&view);
        let terms = vec!["alpha".to_string()];
        let mut ctx = StructuredBridgeContext::default();
        ctx.bridges.insert("p1#1".into(), meta("s1", 1, false, "s1|rel|o1"));
        ctx.bridges.insert("p2#1".into(), meta("s1", 1, false, "s1|rel|o1"));
        ctx.bridges.insert("p3#1".into(), meta("s1", 1, false, "s1|rel|o2"));

        let mut st = SelectionState::new(&view, &texts, &terms, Some(&ctx), 3, true, 1);
        assert!(st.try_admit(0, SelectionPhase::RankedFill));
        assert!(!st.try_admit(1, SelectionPhase::RankedFill), "same-claim dup blocked in RankedFill");
        assert!(!st.try_admit(1, SelectionPhase::Backfill), "same-claim dup blocked in Backfill");
        assert!(st.try_admit(2, SelectionPhase::Backfill), "distinct claim survives Backfill");
        assert!(st.is_covered("alpha"));
        assert_eq!(st.selected(), &[0, 2]);

        let mut st2 = SelectionState::new(&view, &texts, &terms, None, 2, true, 1);
        assert!(st2.try_admit(0, SelectionPhase::RankedFill));
        assert!(!st2.try_admit(1, SelectionPhase::RankedFill), "rev cap blocks in RankedFill");
        assert!(st2.try_admit(1, SelectionPhase::ComplementaryFill), "rev cap bypassed in ComplementaryFill");
    }
}
