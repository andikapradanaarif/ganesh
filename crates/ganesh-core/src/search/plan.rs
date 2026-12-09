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


fn lexical_tokens(query: &str) -> Vec<String> {
    query.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|t| !t.is_empty()).map(str::to_string).collect()
}

const DUAL_NOUN_VERB_PLURALS: &[&str] = &[
    "works", "plays", "means", "shows", "runs", "calls", "turns", "moves", "starts", "stops",
];

fn pluralish(token: &str) -> bool {
    matches!(token, "people" | "men" | "women" | "children" | "data" | "criteria")
        || (token.len() > 3 && token.ends_with('s') && !token.ends_with("ss") && !token.ends_with("us") && !token.ends_with("is")
            && !matches!(token, "does" | "makes" | "says" | "gives" | "takes" | "gets" | "goes" | "uses" | "sees" | "likes" | "loves" | "wants" | "needs" | "feels" | "thinks" | "knows" | "looks" | "seems" | "comes" | "keeps" | "holds" | "lives" | "owns" | "prefers" | "enjoys" | "happens" | "becomes" | "belongs" | "reminds" | "stands" | "symbolizes" | "represents" | "describes" | "helps" | "brings" | "tells" | "asks" | "tries" | "leaves" | "stays"))
}

fn auxiliary(token: &str) -> bool {
    matches!(token, "does" | "did" | "do" | "is" | "was" | "were" | "are" | "has" | "have" | "had" | "will" | "would" | "can" | "could" | "should" | "might" | "may")
}

fn structural_list_or_count(query: &str, lower: &str) -> bool {
    if has_any(lower, &[
        "how many", "in what ways", "list all", "list every", "all of the", "what kinds", "which kinds",
    ]) {
        return true;
    }
    let toks = lexical_tokens(query);
    let multi_quantifier = toks.windows(2).any(|w| {
        (w[0] == "the" && matches!(w[1].as_str(), "two" | "three" | "four" | "five" | "six" | "seven" | "eight" | "nine" | "ten"))
            || w[0] == "both"
            || (w[0] == "all" && w[1] == "the")
    }) || toks.first().is_some_and(|t| t == "list") || toks.iter().any(|t| t == "every");
    if multi_quantifier {
        return true;
    }
    // Present-perfect aggregation: "where has X camped" / "what has X painted".
    if toks.len() >= 4 && matches!(toks[0].as_str(), "where" | "what") && matches!(toks[1].as_str(), "has" | "have") {
        return true;
    }
    // wh-word followed by zero to two modifiers and then a plural noun. This is
    // deliberately grammatical rather than benchmark vocabulary-specific.
    for (i, tok) in toks.iter().enumerate() {
        if !matches!(tok.as_str(), "what" | "which") || i > 2 {
            continue;
        }
        if toks.get(i + 1).is_some_and(|t| t == "kinds") && toks.get(i + 2).is_some_and(|t| t == "of") {
            return true;
        }
        let plural_copula = toks.get(i + 1).is_some_and(|t| matches!(t.as_str(), "are" | "were"));
        let scan_start = if plural_copula { i + 2 } else { i + 1 };
        for (j, tok) in toks.iter().enumerate().skip(scan_start).take(3) {
            if auxiliary(tok) {
                break;
            }
            let dual_allowed = plural_copula
                || toks.get(j + 1).is_some_and(|t| matches!(t.as_str(), "did" | "does" | "has" | "have" | "had" | "do" | "can" | "could" | "would" | "will" | "should" | "are" | "were"));
            if pluralish(tok) && (!DUAL_NOUN_VERB_PLURALS.contains(&tok.as_str()) || dual_allowed) {
                return true;
            }
        }
    }
    false
}

pub fn plan_query(query: &str, top_k: usize) -> QueryPlan {
    let l = query.to_ascii_lowercase();
    let list = structural_list_or_count(query, &l);
    let multihop = has_any(&l, &[" both ", " in common", "compare", "compared to", "same as", "difference between"]);
    let temporal = has_any(&l, &["yesterday", "last week", "last month", "last year", " ago", "before ", "after ", "since "]);
    let current = has_any(&l, &["current", "currently", " now", "latest", "still ", "most recent"]);
    let intent = if multihop {
        QueryIntent::MultiHop
    } else if list {
        QueryIntent::ListOrCount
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

/// Deliberately returns 2: c6b8523 restored this after 1 dropped LoCoMo
/// r10 from 238/304 to 232/304 (cat1 17→14, cat4 106→103).
/// `GANESH_MAX_PER_REV` remains the explicit override.
pub fn planned_max_per_rev(_query: &str, _top_k: usize) -> usize {
    if let Ok(v) = std::env::var("GANESH_MAX_PER_REV") {
        if let Ok(n) = v.parse::<usize>() {
            return n.max(1);
        }
    }
    2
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
        assert_eq!(plan_query("What do Alice and Jon have in common?", 10).intent, QueryIntent::MultiHop);
        assert_eq!(plan_query("What did I do last week?", 10).intent, QueryIntent::Temporal);
        assert_eq!(plan_query("What is my current job?", 10).intent, QueryIntent::CurrentState);
        assert_eq!(plan_query("Where does Alice live?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("What LGBTQ+ events did Melanie attend?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What personality traits does she value?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("Where has Melanie camped?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What has Melanie painted?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What was the page count of the two novels?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What are the benefits?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("Which are the options?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What are some good restaurants?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What works did Mozart compose?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What plays did she see?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What means did they use?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What does Alice like?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("What makes Jon a good mentor?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("What does Melanie's necklace symbolize?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("What color is the car?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("When did she paint the sunrise?", 10).intent, QueryIntent::Single);
    }

    #[test]
    fn expansion_is_inert_for_frozen_topk3() {
        assert!(!plan_query("Which cities has Jon visited?", 3).expanded_recall);
        assert_eq!(planned_candidate_limit("Which cities has Jon visited?", 3, 32), 32);
        assert_eq!(planned_max_per_rev("Which cities has Jon visited?", 3), 2);
        assert!(plan_query("Which cities has Jon visited?", 10).expanded_recall);
        assert_eq!(planned_candidate_limit("Which cities has Jon visited?", 10, 32), 64);
        assert_eq!(planned_max_per_rev("Which cities has Jon visited?", 10), 2);
    }
}
