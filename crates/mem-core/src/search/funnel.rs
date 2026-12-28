use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RetrievalFunnel {
    pub eligible_revisions: usize,
    pub eligible_passages: usize,
    pub lexical_ids: Vec<String>,
    pub dense_ids: Vec<String>,
    pub hop2_ids: Vec<String>,
    pub graph_expanded_ids: Vec<String>,
    pub l1_targeted_ids: Vec<String>,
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
    pub rerank_rank: Option<usize>,
    pub selected_rank: Option<usize>,
    pub delivered_rank: Option<usize>,
    pub in_hop2: bool,
    pub in_graph_expanded: bool,
    pub in_l1_targeted: bool,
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
    if is_eligible_in_store {
        DropStage::MissedRecall
    } else {
        DropStage::IneligibleOrAbsent
    }
}

pub fn attribute_passage(passage_id: &str, funnel: &RetrievalFunnel, top_k: usize, is_eligible_in_store: bool) -> PassageFunnelAttribution {
    let pool_rank = rank(&funnel.pool_ids, passage_id);
    PassageFunnelAttribution {
        passage_id: passage_id.to_string(),
        lexical_rank: rank(&funnel.lexical_ids, passage_id),
        dense_rank: rank(&funnel.dense_ids, passage_id),
        fused_rank: rank(&funnel.fused_pre_truncate_ids, passage_id),
        pool_rank,
        rerank_rank: rank(&funnel.reranked_ids, passage_id),
        selected_rank: rank(&funnel.selected_ids, passage_id),
        delivered_rank: rank(&funnel.delivered_ids, passage_id),
        in_hop2: funnel.hop2_ids.iter().any(|id| id == passage_id),
        in_graph_expanded: funnel.graph_expanded_ids.iter().any(|id| id == passage_id),
        in_l1_targeted: funnel.l1_targeted_ids.iter().any(|id| id == passage_id),
        in_l4_bridge: funnel.l4_bridge_ids.iter().any(|id| id == passage_id),
        stranded_below_wide_precise: funnel.wide_precise_window.is_some_and(|window| pool_rank.is_some_and(|r| r > window)),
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
        let attr = attribute_passage("accept", &f, 3, true);
        assert_eq!(attr.pool_rank, Some(4));
        assert_eq!(attr.rerank_rank, Some(2));
        assert!(attr.stranded_below_wide_precise);
        let shallow = attribute_passage("rerank-low", &f, 3, true);
        assert_eq!(shallow.pool_rank, Some(2));
        assert_eq!(shallow.rerank_rank, Some(4));
        assert!(!shallow.stranded_below_wide_precise, "pool rank inside the precise window is not stranded");
    }
}
