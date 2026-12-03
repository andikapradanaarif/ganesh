use super::*;


/// Conflicting-evidence detection with authority precedence, extracted as a
/// pure function of the selected hit ids and the full eligible candidate
/// pool: revisions sharing one claim key conflict only when the TOP
/// authority is tied — a unique highest-authority claim wins and
/// lower-authority revisions are retired from the answer, matching the
/// documented "supersession follows authority" semantics.
///
/// Detection is independent of retrieval width by construction: the claim
/// keys the answer relies on are seeded from the selected hits, but
/// competing revisions are collected from the ENTIRE candidate pool, not
/// the truncated hit list. Otherwise top_k = 1 would silently crown a
/// winner whenever the tied competitor ranked just below the cut.
/// Candidates whose revisions are ineligible to the caller carry an empty
/// claim key by construction, so the empty-key guard excludes them exactly
/// as read eligibility does everywhere else.
///
/// Returns (any_conflict, loser_revision_ids) — losers are the strictly
/// lower-authority revisions retired when a unique winner exists.
pub(crate) fn conflicting_revisions(
    hit_passage_ids: &[String],
    candidates: &[CandidateRow],
) -> (bool, std::collections::HashSet<String>) {
    let mut seed_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for pid in hit_passage_ids {
        if let Some(row) = candidates.iter().find(|c| c.passage_id == *pid) {
            if !row.claim_key.is_empty() {
                seed_keys.insert(row.claim_key.clone());
            }
        }
    }
    // Competing revisions must be answer-competing evidence FOR THIS QUERY:
    // genuine lexical matches only. Dense-floor/hop-2/graph pool noise never
    // contradicts an answer it does not even address. Without this gate, a
    // noise hit sharing one incidental term would let semantically unrelated
    // pool members manufacture conflicts for unrelated queries.
    let mut claim_auths: std::collections::BTreeMap<String, Vec<(String, i64, std::collections::HashSet<String>)>> = std::collections::BTreeMap::new();
    for row in candidates {
        if row.claim_key.is_empty() || !seed_keys.contains(&row.claim_key) || !row.lexically_matched {
            continue;
        }
        let e = claim_auths.entry(row.claim_key.clone()).or_default();
        if !e.iter().any(|(r, _, _)| *r == row.revision) {
            e.push((row.revision.clone(), row.authority, row.ancestors.clone()));
        }
    }
    // Lineal-ancestry conflict semantics: two candidates represent the SAME
    // position only when one descends from the other in the supersession
    // graph. Correction histories can BRANCH — independent corrections of a
    // shared ancestor neither descend from each other and may assert
    // incompatible positions, so root-only grouping would suppress exactly
    // the unresolved dispute this detection exists to expose. Because
    // ancestry comes from full revision metadata including deletion
    // tombstones, linear chains never false-conflict even when intermediate
    // links are ineligible or purged, while branches always conflict.
    let mut conflicted = false;
    let mut loser_revs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let related = |a: &(String, i64, std::collections::HashSet<String>), b: &(String, i64, std::collections::HashSet<String>)| {
        a.2.contains(&b.0) || b.2.contains(&a.0)
    };
    for members in claim_auths.values() {
        if members.len() < 2 {
            continue;
        }
        let max_auth = members.iter().map(|(_, a, _)| *a).max().unwrap_or(0);
        let tops: Vec<&(String, i64, std::collections::HashSet<String>)> =
            members.iter().filter(|(_, a, _)| *a == max_auth).collect();
        // Conflict when any two TOP-authority members are lineally unrelated:
        // independent positions tied at the authority ceiling with no winner.
        let mut tied_independent = false;
        for i in 0..tops.len() {
            for j in (i + 1)..tops.len() {
                if !related(tops[i], tops[j]) {
                    tied_independent = true;
                }
            }
        }
        if tied_independent {
            conflicted = true;
        } else {
            // A unique winning position retires strictly-lower INDEPENDENT
            // positions. Members lineally related to a top member are the
            // winning lineage's own history — neither winners nor losers.
            for m in members {
                if m.1 < max_auth && !tops.iter().any(|t| related(m, t)) {
                    loser_revs.insert(m.0.clone());
                }
            }
        }
    }
    (conflicted, loser_revs)
}
