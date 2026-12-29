use serde::{Deserialize, Serialize};

/// Typed dense-recall execution status — observational only. `dense_ran` on
/// the funnel stays exactly synchronized with `Executed` so existing
/// consumers keep working; the typed status additionally distinguishes an
/// intentionally skipped scan (narrow queries pass no embedding) from a
/// failed embedding, a vector-space mismatch, and a missing matrix.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenseExecution {
    /// Dense recall was never requested for this read (no query embedding
    /// was computed — e.g. narrow lexical or L0/L1 adaptive rounds).
    #[default]
    NotRequested,
    /// The embedder backend itself is unavailable.
    EmbedderUnavailable,
    /// An embedding was requested but `embed_query` returned nothing.
    QueryEmbeddingFailed,
    /// The store was embedded under a different vector space than the active
    /// backend — the dense scan is correctly skipped until re-embedding.
    ModelMismatch,
    /// Vector spaces match but no dense matrix is materialized.
    MatrixUnavailable,
    /// The dense scan genuinely executed (possibly finding zero neighbors).
    Executed,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RetrievalFunnel {
    /// Typed dense execution status; `dense_ran` below is exactly
    /// `dense_execution == DenseExecution::Executed`.
    pub dense_execution: DenseExecution,
    pub eligible_revisions: usize,
    pub eligible_passages: usize,
    pub lexical_ids: Vec<String>,
    pub dense_ids: Vec<String>,
    /// Whether dense recall actually executed (embedder available) — empty
    /// `dense_ids` is then distinguishable from a skipped dense scan.
    pub dense_ran: bool,
    pub hop2_ids: Vec<String>,
    pub graph_expanded_ids: Vec<String>,
    pub l1_targeted_ids: Vec<String>,
    /// Whether the L4 bridge-discovery pass genuinely executed — including
    /// rounds that executed and found zero bridges. This is the honest
    /// conditional-recall denominator: an empty discovery set means "ran,
    /// found nothing", which is evidence, while `false` means the ladder
    /// terminated before L4 and the absence of bridges means nothing.
    pub l4_discovery_ran: bool,
    /// Every bridge candidate `bridge_passages` discovered for the L4 round,
    /// BEFORE the admission cap — supersets `l4_bridge_ids`.
    pub l4_discovered_ids: Vec<String>,
    pub l4_bridge_ids: Vec<String>,
    pub fused_pre_truncate_ids: Vec<String>,
    pub pool_ids: Vec<String>,
    pub subject_filtered_ids: Vec<String>,
    pub reranked_ids: Vec<String>,
    pub rerank_ran: bool,
    pub wide_precise_window: Option<usize>,
    pub selected_ids: Vec<String>,
    pub delivered_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropStage {
    IneligibleOrAbsent,
    MissedRecall,
    DroppedAtBridgeAdmission,
    DroppedAtFusion,
    DroppedAtSubjectFilter,
    DroppedAtRerank,
    DroppedAtSelection,
    DroppedAtAcceptance,
    Delivered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassageFunnelAttribution {
    pub passage_id: String,
    pub lexical_rank: Option<usize>,
    pub dense_rank: Option<usize>,
    pub fused_rank: Option<usize>,
    pub pool_rank: Option<usize>,
    pub subject_filtered_rank: Option<usize>,
    pub rerank_rank: Option<usize>,
    pub selected_rank: Option<usize>,
    pub delivered_rank: Option<usize>,
    pub in_hop2: bool,
    pub in_graph_expanded: bool,
    pub in_l1_targeted: bool,
    pub in_l4_discovered: bool,
    pub in_l4_bridge: bool,
    pub stranded_below_wide_precise: bool,
    pub drop_stage: DropStage,
}

fn rank(ids: &[String], passage_id: &str) -> Option<usize> {
    ids.iter().position(|id| id == passage_id).map(|i| i + 1)
}

pub fn classify_drop_stage(passage_id: &str, funnel: &RetrievalFunnel, top_k: usize, is_eligible_in_store: bool) -> DropStage {
    if funnel.delivered_ids.iter().any(|id| id == passage_id) {
        return DropStage::Delivered;
    }
    if funnel.selected_ids.iter().any(|id| id == passage_id) {
        return DropStage::DroppedAtAcceptance;
    }
    if funnel.rerank_ran {
        if let Some(rerank_rank) = rank(&funnel.reranked_ids, passage_id) {
            return if rerank_rank > top_k { DropStage::DroppedAtRerank } else { DropStage::DroppedAtSelection };
        }
    } else if funnel.subject_filtered_ids.iter().any(|id| id == passage_id) {
        return DropStage::DroppedAtSelection;
    }
    if funnel.pool_ids.iter().any(|id| id == passage_id) && !funnel.subject_filtered_ids.iter().any(|id| id == passage_id) {
        return DropStage::DroppedAtSubjectFilter;
    }
    if funnel.fused_pre_truncate_ids.iter().any(|id| id == passage_id)
        || funnel.lexical_ids.iter().any(|id| id == passage_id)
        || funnel.dense_ids.iter().any(|id| id == passage_id)
        || funnel.hop2_ids.iter().any(|id| id == passage_id)
        || funnel.graph_expanded_ids.iter().any(|id| id == passage_id)
        || funnel.l1_targeted_ids.iter().any(|id| id == passage_id)
        || funnel.l4_bridge_ids.iter().any(|id| id == passage_id)
    {
        return DropStage::DroppedAtFusion;
    }
    // A discovered-but-unadmitted L4 bridge never entered fusion — the
    // admission cap dropped it. That is a distinct, attributable loss and
    // must never be mislabeled as a recall miss.
    if funnel.l4_discovered_ids.iter().any(|id| id == passage_id) {
        return DropStage::DroppedAtBridgeAdmission;
    }
    if is_eligible_in_store {
        DropStage::MissedRecall
    } else {
        DropStage::IneligibleOrAbsent
    }
}

pub fn attribute_passage(passage_id: &str, funnel: &RetrievalFunnel, top_k: usize, is_eligible_in_store: bool) -> PassageFunnelAttribution {
    let pool_rank = rank(&funnel.pool_ids, passage_id);
    let subject_filtered_rank = rank(&funnel.subject_filtered_ids, passage_id);
    let in_l4_bridge = funnel.l4_bridge_ids.iter().any(|id| id == passage_id);
    PassageFunnelAttribution {
        passage_id: passage_id.to_string(),
        lexical_rank: rank(&funnel.lexical_ids, passage_id),
        dense_rank: rank(&funnel.dense_ids, passage_id),
        fused_rank: rank(&funnel.fused_pre_truncate_ids, passage_id),
        pool_rank,
        subject_filtered_rank,
        rerank_rank: rank(&funnel.reranked_ids, passage_id),
        selected_rank: rank(&funnel.selected_ids, passage_id),
        delivered_rank: rank(&funnel.delivered_ids, passage_id),
        in_hop2: funnel.hop2_ids.iter().any(|id| id == passage_id),
        in_graph_expanded: funnel.graph_expanded_ids.iter().any(|id| id == passage_id),
        in_l1_targeted: funnel.l1_targeted_ids.iter().any(|id| id == passage_id),
        in_l4_discovered: funnel.l4_discovered_ids.iter().any(|id| id == passage_id),
        in_l4_bridge,
        // The precise window applies to the subject-filtered rerank input
        // order, not the raw pool: a passage can sit deep in the pool yet be
        // scored precisely because the subject filter compacted the batch.
        // Rescored L4 bridges are never backfill by construction — the
        // memoized cascade clamp is a placement mechanism, not skipped
        // scoring — so bridge passages are never labeled stranded.
        stranded_below_wide_precise: funnel.wide_precise_window.is_some_and(|window| subject_filtered_rank.is_some_and(|r| r > window)) && !in_l4_bridge,
        drop_stage: classify_drop_stage(passage_id, funnel, top_k, is_eligible_in_store),
    }
}

pub fn best_fact_drop_stage(stages: impl IntoIterator<Item = DropStage>) -> DropStage {
    stages.into_iter().max().unwrap_or(DropStage::IneligibleOrAbsent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn funnel() -> RetrievalFunnel {
        RetrievalFunnel {
            lexical_ids: vec!["fusion".into()],
            dense_ids: vec!["fusion".into()],
            fused_pre_truncate_ids: vec!["pool".into(), "fusion".into()],
            pool_ids: vec!["subject".into(), "rerank-low".into(), "rerank-high".into(), "accept".into(), "delivered".into()],
            subject_filtered_ids: vec!["rerank-low".into(), "rerank-high".into(), "accept".into(), "delivered".into()],
            reranked_ids: vec!["delivered".into(), "accept".into(), "rerank-high".into(), "rerank-low".into()],
            rerank_ran: true,
            selected_ids: vec!["delivered".into(), "accept".into()],
            delivered_ids: vec!["delivered".into()],
            ..RetrievalFunnel::default()
        }
    }

    #[test]
    fn classifies_every_drop_stage() {
        let f = funnel();
        assert_eq!(classify_drop_stage("delivered", &f, 3, true), DropStage::Delivered);
        assert_eq!(classify_drop_stage("accept", &f, 3, true), DropStage::DroppedAtAcceptance);
        assert_eq!(classify_drop_stage("rerank-high", &f, 3, true), DropStage::DroppedAtSelection);
        assert_eq!(classify_drop_stage("rerank-low", &f, 3, true), DropStage::DroppedAtRerank);
        assert_eq!(classify_drop_stage("subject", &f, 3, true), DropStage::DroppedAtSubjectFilter);
        assert_eq!(classify_drop_stage("fusion", &f, 3, true), DropStage::DroppedAtFusion);
        assert_eq!(classify_drop_stage("missing", &f, 3, true), DropStage::MissedRecall);
        assert_eq!(classify_drop_stage("missing", &f, 3, false), DropStage::IneligibleOrAbsent);
    }

    #[test]
    fn unrerranked_subject_survivor_is_selection_drop() {
        let mut f = funnel();
        f.rerank_ran = false;
        f.reranked_ids.clear();
        assert_eq!(classify_drop_stage("rerank-high", &f, 3, true), DropStage::DroppedAtSelection);
    }

    #[test]
    fn fact_stage_uses_best_surviving_acceptable_passage() {
        assert_eq!(
            best_fact_drop_stage([DropStage::MissedRecall, DropStage::DroppedAtFusion, DropStage::Delivered]),
            DropStage::Delivered
        );
        assert_eq!(
            best_fact_drop_stage([DropStage::IneligibleOrAbsent, DropStage::DroppedAtSelection, DropStage::DroppedAtRerank]),
            DropStage::DroppedAtSelection
        );
        assert_eq!(best_fact_drop_stage([]), DropStage::IneligibleOrAbsent);
    }

    #[test]
    fn attribution_ranks_are_one_based_and_wide_stranding_uses_pool_position() {
        let mut f = funnel();
        f.wide_precise_window = Some(2);
        // "accept" sits at subject-filtered rank 3 — outside window=2.
        let attr = attribute_passage("accept", &f, 3, true);
        assert_eq!(attr.pool_rank, Some(4));
        assert_eq!(attr.subject_filtered_rank, Some(3));
        assert_eq!(attr.rerank_rank, Some(2));
        assert!(attr.stranded_below_wide_precise);
        // "rerank-low" is subject-filtered rank 1 — inside the precise window
        // even though its raw pool rank is 2 and its rerank rank 4.
        let shallow = attribute_passage("rerank-low", &f, 3, true);
        assert_eq!(shallow.pool_rank, Some(2));
        assert_eq!(shallow.subject_filtered_rank, Some(1));
        assert_eq!(shallow.rerank_rank, Some(4));
        assert!(!shallow.stranded_below_wide_precise, "subject-filtered rank inside the precise window is not stranded");
    }
    /// Deep pool rank but shallow subject-filtered rank must not be labeled
    /// stranded — the precise window applies to the rerank input order, not
    /// the raw pool order.
    #[test]
    fn stranding_uses_subject_filtered_rank_not_pool_rank() {
        let mut f = funnel();
        // Rebuild pool with 15 entries so pool_rank is deep while the
        // subject-filtered order stays compact.
        let mut pool: Vec<String> = (1..=15).map(|i| format!("pad{i}")).collect();
        pool.push("deep-but-filtered".into());
        f.pool_ids = pool;
        f.subject_filtered_ids = vec!["x".into(), "y".into(), "z".into(), "deep-but-filtered".into()];
        f.reranked_ids = f.subject_filtered_ids.clone();
        f.wide_precise_window = Some(12);
        let attr = attribute_passage("deep-but-filtered", &f, 6, true);
        assert_eq!(attr.pool_rank, Some(16));
        assert_eq!(attr.subject_filtered_rank, Some(4));
        assert!(!attr.stranded_below_wide_precise, "subject-filtered rank 4 within window 12 is precisely scored");
        // A passage outside the window IS stranded.
        f.subject_filtered_ids = (1..=20).map(|i| format!("sf{i}")).collect();
        let stranded = attribute_passage("sf15", &f, 6, true);
        assert_eq!(stranded.subject_filtered_rank, Some(15));
        assert!(stranded.stranded_below_wide_precise);
    }

    /// Rescored L4 bridges are never stranded backfill — the memoized
    /// cascade clamp places them, it does not skip their scoring.
    #[test]
    fn l4_bridge_is_never_stranded() {
        let mut f = funnel();
        f.subject_filtered_ids = (1..=20).map(|i| format!("sf{i}")).collect();
        f.l4_bridge_ids = vec!["sf15".into()];
        f.wide_precise_window = Some(12);
        let attr = attribute_passage("sf15", &f, 6, true);
        assert_eq!(attr.subject_filtered_rank, Some(15));
        assert!(attr.in_l4_bridge);
        assert!(!attr.stranded_below_wide_precise, "bridge passages are rescored, never backfill");
    }

    #[test]
    fn drop_stage_ordering_places_bridge_admission_between_recall_and_fusion() {
        assert!(DropStage::MissedRecall < DropStage::DroppedAtBridgeAdmission);
        assert!(DropStage::DroppedAtBridgeAdmission < DropStage::DroppedAtFusion);
        assert!(DropStage::IneligibleOrAbsent < DropStage::MissedRecall);
    }

    #[test]
    fn discovered_but_unadmitted_bridge_is_bridge_admission_drop() {
        let mut f = funnel();
        // "bridge7" was discovered by bridge_passages but cut by the
        // admission cap: present in l4_discovered_ids, absent everywhere
        // downstream.
        f.l4_discovered_ids = vec!["bridge1".into(), "bridge7".into()];
        f.l4_bridge_ids = vec!["bridge1".into()];
        assert_eq!(classify_drop_stage("bridge7", &f, 3, true), DropStage::DroppedAtBridgeAdmission);
        // An admitted bridge that then fell out at fusion is NOT an
        // admission drop.
        assert_eq!(classify_drop_stage("bridge1", &f, 3, true), DropStage::DroppedAtFusion);
        // A passage with no discovery record remains an honest recall miss.
        assert_eq!(classify_drop_stage("missing", &f, 3, true), DropStage::MissedRecall);
        let attr = attribute_passage("bridge7", &f, 3, true);
        assert!(attr.in_l4_discovered);
        assert!(!attr.in_l4_bridge);
        assert_eq!(attr.drop_stage, DropStage::DroppedAtBridgeAdmission);
    }

    /// No precise window exists when the wide cascade never ran — the
    /// attribution must reflect exact scoring for every candidate.
    #[test]
    fn no_window_means_never_stranded() {
        let mut f = funnel();
        f.wide_precise_window = None;
        f.subject_filtered_ids = (1..=20).map(|i| format!("sf{i}")).collect();
        let attr = attribute_passage("sf15", &f, 6, true);
        assert!(!attr.stranded_below_wide_precise);
    }

}