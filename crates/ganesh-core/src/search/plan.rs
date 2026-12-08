//! Zero-LLM structural query planning for conversational retrieval. This is
//! deliberately lexical and deterministic; it only changes recall breadth in
//! top_k > 3 mode and is completely inert for the frozen top_k = 3 gates.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryIntent {
    Single,
    ListOrCount,
    MultiHop,
    Temporal,
    CurrentState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryPlan {
    pub intent: QueryIntent,
    pub expanded_recall: bool,
}

fn has_any(lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| lower.contains(n))
}

pub fn plan_query(query: &str, top_k: usize) -> QueryPlan {
    let l = query.to_ascii_lowercase();
    let list = has_any(&l, &[
        "what activities", "what items", "what events", "what books", "what places",
        "which cities", "which activities", "which items", "which events", "which books", "which places",
        "how many", "list all", "list every", "all of the", "every ", "what kinds", "which kinds",
    ]);
    let multihop = has_any(&l, &[" both ", " in common", "compare", "compared to", "same as", "difference between"]);
    let temporal = has_any(&l, &["yesterday", "last week", "last month", "last year", " ago", "before ", "after ", "since "]);
    let current = has_any(&l, &["current", "currently", " now", "latest", "still ", "most recent"]);
    let intent = if list {
        QueryIntent::ListOrCount
    } else if multihop {
        QueryIntent::MultiHop
    } else if temporal {
        QueryIntent::Temporal
    } else if current {
        QueryIntent::CurrentState
    } else {
        QueryIntent::Single
    };
    QueryPlan {
        intent,
        expanded_recall: top_k > 3 && matches!(intent, QueryIntent::ListOrCount | QueryIntent::MultiHop),
    }
}

pub fn planned_max_per_rev(query: &str, top_k: usize) -> usize {
    if let Ok(v) = std::env::var("GANESH_MAX_PER_REV") {
        if let Ok(n) = v.parse::<usize>() {
            return n.max(1);
        }
    }
    if plan_query(query, top_k).expanded_recall { 1 } else { 2 }
}

pub fn planned_candidate_limit(query: &str, top_k: usize, configured: usize) -> usize {
    if plan_query(query, top_k).expanded_recall { configured.max(64) } else { configured }
}

pub fn planned_top_k(query: &str, top_k: usize) -> usize {
    if top_k > 3 && plan_query(query, top_k).expanded_recall { top_k.max(16) } else { top_k }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_structural_intents() {
        assert_eq!(plan_query("What activities did Alice do?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("Which cities has Jon visited?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("How many items did she buy?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What do both Alice and Jon enjoy?", 10).intent, QueryIntent::MultiHop);
        assert_eq!(plan_query("What did I do last week?", 10).intent, QueryIntent::Temporal);
        assert_eq!(plan_query("What is my current job?", 10).intent, QueryIntent::CurrentState);
        assert_eq!(plan_query("Where does Alice live?", 10).intent, QueryIntent::Single);
    }

    #[test]
    fn expansion_is_inert_for_frozen_topk3() {
        assert!(!plan_query("Which cities has Jon visited?", 3).expanded_recall);
        assert_eq!(planned_candidate_limit("Which cities has Jon visited?", 3, 32), 32);
        assert_eq!(planned_max_per_rev("Which cities has Jon visited?", 3), 2);
        assert!(plan_query("Which cities has Jon visited?", 10).expanded_recall);
        assert_eq!(planned_candidate_limit("Which cities has Jon visited?", 10, 32), 64);
        assert_eq!(planned_max_per_rev("Which cities has Jon visited?", 10), 1);
    }
}
