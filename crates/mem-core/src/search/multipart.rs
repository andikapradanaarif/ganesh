//! Conservative multi-part question decomposition. Detection is deliberately
//! structural and narrow: ordinary single-clause questions return `None`, so
//! the frozen retrieval path remains byte-for-byte unchanged.

use super::tokenize::query_terms;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MultiPartQuery {
    /// Stemmed content-term set for each detected clause, in question order.
    pub(crate) clauses: Vec<Vec<String>>,
}

fn normalized_clause_terms(text: &str) -> Vec<String> {
    query_terms(text)
}

fn distinct_two(a: Vec<String>, b: Vec<String>) -> Option<Vec<Vec<String>>> {
    if a.is_empty() || b.is_empty() || a == b {
        return None;
    }
    // Clause-specific means exactly that: shared actors, framing verbs and
    // copulae cannot be evidence that a passage belongs to one side of the
    // conjunction. Remove the intersection when both sides retain a
    // distinctive content term; degenerate pairs conservatively stay undetected.
    let aset: std::collections::BTreeSet<_> = a.iter().cloned().collect();
    let bset: std::collections::BTreeSet<_> = b.iter().cloned().collect();
    let a_unique: Vec<String> = aset.difference(&bset).cloned().collect();
    let b_unique: Vec<String> = bset.difference(&aset).cloned().collect();
    if a_unique.is_empty() || b_unique.is_empty() {
        None
    } else {
        Some(vec![a_unique, b_unique])
    }
}

fn conjunctive_object_text(text: &str) -> String {
    // In pairs embedded in a larger question ("jogging and yoga did Alice
    // complete"), the right object ends before the shared predicate. Keep
    // multi-word objects but cut at common auxiliaries/copulae so actor and
    // framing terms cannot masquerade as clause-specific evidence.
    let stop = [" did ", " does ", " do ", " has ", " have ", " had ", " was ", " were ", " is ", " are "];
    let padded = format!(" {} ", text.trim());
    let mut end = text.len();
    for marker in stop {
        if let Some(pos) = padded.find(marker) {
            end = end.min(pos.saturating_sub(1));
        }
    }
    text[..end.min(text.len())].trim().to_string()
}

fn interrogative_start(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    ["who", "what", "when", "where", "why", "how"].iter().any(|w| {
        lower == *w || lower.starts_with(&format!("{w} "))
    })
}

/// Detect explicit two-clause interrogatives and strict conjunctive noun-pair
/// questions. Returns at most two clauses; broader conjunctions intentionally
/// remain on the ordinary path rather than risking frozen-query behavior.
pub(crate) fn detect(query: &str) -> Option<MultiPartQuery> {
    let compact = query.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = compact.to_ascii_lowercase();

    // Explicit two-part interrogative: "When was X approved, and when did Y
    // finish?" (comma optional). Requiring both sides to begin with a wh/how
    // word keeps ordinary single-clause uses of "and" inert.
    for sep in [", and ", " and "] {
        if let Some((left, right)) = lower.split_once(sep) {
            let right = right.trim_end_matches(['?', '.', '!']);
            if interrogative_start(left) && interrogative_start(right) {
                if let Some(clauses) = distinct_two(normalized_clause_terms(left), normalized_clause_terms(right)) {
                    return Some(MultiPartQuery { clauses });
                }
            }
        }
    }

    // Strict "both X and Y" pair. Keep the extraction bounded to the words
    // immediately surrounding the pair; the stemmer removes shared framing.
    if let Some(both_pos) = lower.find("both ") {
        let after = &lower[both_pos + 5..];
        if let Some((left, right)) = after.split_once(" and ") {
            let left = left.trim_start_matches([' ', ',']).trim();
            let right = right.trim_end_matches(['?', '.', '!']).trim();
            let right = conjunctive_object_text(right);
            if !left.is_empty() && !right.is_empty() {
                if let Some(clauses) = distinct_two(normalized_clause_terms(left), normalized_clause_terms(&right)) {
                    return Some(MultiPartQuery { clauses });
                }
            }
        }
    }

    // Quantity/activity conjunctions such as "How many hours of jogging and
    // yoga ...". This is intentionally limited to how-much/many questions
    // with a prepositional object before the conjunction.
    if (lower.starts_with("how many ") || lower.starts_with("how much ")) && lower.contains(" of ") {
        if let Some((_, object_part)) = lower.split_once(" of ") {
            if let Some((left, right)) = object_part.split_once(" and ") {
                let right = right.trim_end_matches(['?', '.', '!']);
                let right = conjunctive_object_text(right);
                if !left.trim().is_empty() && !right.is_empty() {
                    if let Some(clauses) = distinct_two(normalized_clause_terms(left), normalized_clause_terms(&right)) {
                        return Some(MultiPartQuery { clauses });
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_only_structural_two_part_questions() {
        let q = detect("When was the database approved, and when did the migration finish?").unwrap();
        assert_eq!(q.clauses.len(), 2);
        assert!(q.clauses[0].iter().any(|t| t.contains("databas") || t == "database"));
        assert!(q.clauses[1].iter().any(|t| t.contains("migrat") || t == "migration"));
        assert!(detect("When did the team discuss the database and migration?").is_none());
        assert!(detect("Who created Node.js?").is_none());
    }

    #[test]
    fn detects_strict_conjunctive_pairs() {
        let qty = detect("How many hours of jogging and yoga did Alice complete?").unwrap();
        assert!(qty.clauses[0].iter().any(|t| t.starts_with("jog")), "{:?}", qty.clauses);
        assert!(qty.clauses[1].iter().any(|t| t == "yoga"), "{:?}", qty.clauses);
        assert!(!qty.clauses[1].iter().any(|t| t == "alice" || t == "complete"), "shared framing is not clause-specific: {:?}", qty.clauses);
        assert!(detect("What happened both at home and at work?").is_some());
    }
}
