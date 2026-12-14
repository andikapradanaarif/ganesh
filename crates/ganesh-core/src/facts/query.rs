//! Read-side fact retrieval: deterministic recall over project-local entity
//! identity, derived BM25 text and optional dense vectors, followed by the
//! fail-closed temporal/support visibility filter.
//!
//! Visibility is determined before recall truncation. BM25 and dense candidate
//! limits are performance devices only; a private or otherwise ineligible fact
//! must never consume a recall slot that belongs to caller-visible evidence.

use super::*;
use crate::store::{Store, StoreError};
use rusqlite::params;
use std::collections::{HashMap, HashSet};

/// Minimum cosine similarity for dense recall evidence. Dense cosine
/// contributes ranking evidence, never visibility: a low score can only
/// weaken ordering, and the withdraw-safe visible-vector recompute (not this
/// threshold) is what keeps a revoked tag from pulling a fact. Frozen at 0.15
/// with the `4512cf1` retrieval baseline; raising it is a retrieval-policy
/// change that requires a paired evaluation. (Measured noise-floor data —
/// unrelated pairs cosine 0.40-0.52, genuine matches 0.77-0.81 — is recorded
/// in the e206d6d commit message for that future paired experiment.)
pub(crate) const DENSE_RECALL_MIN_SIM: f32 = 0.15;

pub(crate) fn phrase_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub(crate) fn phrase_contained(haystack: &[String], needle: &[String]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

// Conversational framing words aren't part of the frozen corpus stoplist.
pub(super) fn content_terms(text: &str) -> Vec<String> {
    crate::search::query_terms(text).into_iter()
        .filter(|term| !matches!(term.as_str(), "you" | "some" | "would" | "my"))
        .collect()
}

fn fts_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

pub(crate) fn assertion_time_for_supports(
    rows: &[(String, String)],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    fallback: &str,
) -> String {
    // Assertion time is a real instant, not a string: mixed ISO precisions
    // (bare dates versus RFC3339 UTC datetimes) must compare by their parsed
    // epoch, because lexicographic ordering of mixed-precision strings is not
    // guaranteed to reflect chronology. The original surface string of the
    // winning instant is preserved for display.
    rows.iter()
        .filter_map(|(_, revision)| eligible.get(revision).and_then(|meta| meta.occurred_at.as_deref()))
        .max_by_key(|occurred| unix_seconds_from_iso(occurred).unwrap_or(i64::MIN))
        .unwrap_or(fallback)
        .to_string()
}

/// One belief-resolved fact row with its caller-visible citation tokens and
/// derived assertion time. This is the shared currency of fact search and
/// entity profiles: both must agree on which rows constitute the current
/// valid belief state before either applies its own display projection.
pub(crate) struct BeliefRow<'a> {
    pub fact: &'a FactRow,
    pub tags: Vec<String>,
    pub citations: Vec<String>,
    pub asserted_at: String,
}

/// Load every durable assertion row attached to the given facts (chunked to
/// stay under SQLite's bound-variable limit, same discipline as supports).
pub(crate) fn assertions_by_fact(store: &Store, fact_ids: &[String]) -> Result<HashMap<String, Vec<AssertionRow>>, StoreError> {
    let mut out: HashMap<String, Vec<AssertionRow>> = HashMap::new();
    if fact_ids.is_empty() {
        return Ok(out);
    }
    for chunk in fact_ids.chunks(500) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT {ASSERTION_COLUMNS} FROM fact_assertions WHERE fact_id IN ({marks}) ORDER BY fact_id, valid_from_epoch, assertion_id");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), assertion_from_row)?;
        for row in rows {
            let row = row?;
            out.entry(row.fact_id.clone()).or_default().push(row);
        }
    }
    Ok(out)
}

/// Load support-group structure for the given assertions: per assertion, the
/// conjunctive groups with each span's passage and backing revision.
/// Passages deleted by retention purges simply have no join row, so their
/// groups are incomplete — fail-closed by construction.
pub(crate) fn support_groups_by_assertion(
    store: &Store,
    assertion_ids: &[String],
) -> Result<HashMap<String, Vec<GroupRow>>, StoreError> {
    let mut out: HashMap<String, Vec<GroupRow>> = HashMap::new();
    if assertion_ids.is_empty() {
        return Ok(out);
    }
    for chunk in assertion_ids.chunks(500) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT g.assertion_id, g.group_id, g.passage_id, p.revision, g.group_size FROM fact_support_groups g
             JOIN passages p ON p.id = g.passage_id WHERE g.assertion_id IN ({marks})
             ORDER BY g.assertion_id, g.group_id, g.passage_id"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?, row.get::<_, i64>(4)?))
        })?;
        for row in rows {
            let (assertion, group, passage, revision, group_size) = row?;
            out.entry(assertion).or_default().push((group, passage, revision, group_size));
        }
    }
    Ok(out)
}

/// Per-fact assertion-derived read projection: caller-visible citations,
/// tags and assertion time computed strictly from currently eligible
/// assertions. A fact carrying assertion rows is governed entirely by them;
/// facts with zero assertion rows (pre-M3.6-C stores never merged since)
/// fall back to the legacy union path unchanged.
/// Passage/revision backing pair for one evidentiary span.
type BackingPair = (String, String);
/// One timeline epoch entry: (epoch seconds, valid_from, winners) where each
/// winner is (row-insertion order tiebreak, object identity key, fact id).
type EpochWinners = Vec<(i64, String, String)>;
type EpochEntry = (i64, String, EpochWinners);
/// Raw support-group row: (group_id, passage_id, revision, group_size).
/// `group_size` is the write-time conjunctive cardinality of the group: a
/// group is complete only when ALL originally written spans survive and are
/// caller-eligible — partial row loss (compliance purges pre-dating the
/// whole-group cascade, manual tampering) fails closed, never shrunken-open.
type GroupRow = (String, String, String, i64);
/// Eligible assertion with the deduplicated backing of its complete groups.
type EligibleAssertion<'a> = (&'a AssertionRow, Vec<BackingPair>);

/// Evaluate assertion evidentiary force: an assertion is eligible iff at
/// least one of its conjunctive support groups is COMPLETE — every span in
/// the group backed by a caller-eligible, non-revoked revision with an
/// existing citation row. Withdrawing any single span kills its group; the
/// assertion survives iff another group remains complete. Group rows arrive
/// ordered by (assertion, group, passage) from SQL, so grouping is a linear
/// scan. Returns each eligible assertion with the deduplicated passage/
/// revision backing of its complete groups, in deterministic order.
fn eligible_assertions<'a>(
    assertions: &'a [AssertionRow],
    groups: &HashMap<String, Vec<GroupRow>>,
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    citation_keys: &HashSet<(String, String)>,
) -> Vec<EligibleAssertion<'a>> {
    let mut out = Vec::new();
    for assertion in assertions {
        let rows = groups.get(&assertion.assertion_id).cloned().unwrap_or_default();
        // Linear grouping of the ordered rows into (passage, revision) lists
        // keyed by group id, preserving first-seen group order.
        let mut order: Vec<String> = Vec::new();
        let mut grouped: HashMap<String, Vec<(String, String)>> = HashMap::new();
        let mut expected_sizes: HashMap<String, i64> = HashMap::new();
        for (group, passage, revision, group_size) in rows {
            if !grouped.contains_key(&group) {
                order.push(group.clone());
            }
            expected_sizes.entry(group.clone()).or_insert(group_size);
            grouped.entry(group).or_default().push((passage, revision));
        }
        let mut backing: Vec<(String, String)> = Vec::new();
        for key in order {
            let spans = &grouped[&key];
            let expected = expected_sizes.get(&key).copied().unwrap_or(1).max(1) as usize;
            let complete = spans.len() == expected
                && spans.iter().all(|(passage, revision)| {
                    eligible.contains_key(revision.as_str())
                        && citation_keys.contains(&(passage.clone(), crate::citation::token_for(passage)))
                });
            if complete {
                for pair in spans {
                    if !backing.contains(pair) {
                        backing.push(pair.clone());
                    }
                }
            }
        }
        if !backing.is_empty() {
            out.push((assertion, backing));
        }
    }
    out
}

/// Recompute the valid-time singleton timeline over eligible assertions in
/// one claim slot and rewrite the participating fact rows IN PLACE with the
/// derived effective state. Insertion order is irrelevant by construction:
/// only assertion valid time, authority and object identity decide. Interval
/// and conflict structure fall out of the same rules as the write-time
/// timeline, so in-order stores observe no behavior change while
/// out-of-order evidence converges on the identical projection.
fn recompute_singleton_slot(
    facts: &mut [FactRow],
    members: &[usize],
    eligible_map: &HashMap<String, Vec<EligibleAssertion<'_>>>,
    legacy_ok: &HashMap<String, bool>,
    as_of_epoch: i64,
) {
    // (epoch, authority, object_key, fact_id, valid_from display string)
    let mut entries: Vec<(i64, i64, String, String, String)> = Vec::new();
    for &member in members {
        let fact = &facts[member];
        if let Some(list) = eligible_map.get(&fact.fact_id) {
            // Entries carry the fact's PROJECTED canonical object identity
            // rather than per-assertion enrichment levels: object entity
            // enrichment is provenance metadata (E9), and every assertion of
            // one fact asserts the same object value — only the projected
            // surviving enrichment decides identity, so cross-date
            // reconfirmations of one row can never false-conflict with
            // themselves across enrichment boundaries.
            let canonical = object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text);
            for (assertion, _) in list {
                entries.push((
                    assertion.valid_from_epoch,
                    assertion.authority,
                    canonical.clone(),
                    fact.fact_id.clone(),
                    assertion.valid_from.clone(),
                ));
            }
        } else if legacy_ok.get(&fact.fact_id).copied().unwrap_or(false) {
            // Legacy pre-M3.6-C rows (zero assertion rows) participate with
            // their durable write-time shape whenever their legacy evidence
            // survives — mixed slots never collapse legacy history simply
            // because a sibling row carries assertions.
            entries.push((
                fact.valid_from_epoch,
                fact.authority,
                object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text),
                fact.fact_id.clone(),
                fact.valid_from.clone(),
            ));
        }
    }
    entries.sort();
    entries.dedup();
    if entries.is_empty() {
        return;
    }
    // Group by epoch: winning object identities are the max-authority
    // assertions at that instant, deduplicated by object identity.
    struct Interval {
        epoch: i64,
        valid_from: String,
        until_epoch: Option<i64>,
        until_valid_from: Option<String>,
        winners: Vec<(String, String)>, // (object_key, fact_id)
    }
    let mut epochs: Vec<EpochEntry> = Vec::new();
    for (epoch, authority, object, fact_id, valid_from) in entries {
        if let Some((e, _, wins)) = epochs.last_mut() {
            if *e == epoch {
                wins.push((authority, object, fact_id));
                continue;
            }
        }
        epochs.push((epoch, valid_from, vec![(authority, object, fact_id)]));
    }
    let mut intervals: Vec<Interval> = Vec::new();
    for (i, (epoch, valid_from, wins)) in epochs.iter().enumerate() {
        let max_auth = wins.iter().map(|(a, _, _)| *a).max().unwrap_or(i64::MIN);
        let mut winners: Vec<(String, String)> = Vec::new();
        let mut winner_objects: HashSet<&str> = HashSet::new();
        for (authority, object, fact_id) in wins {
            if *authority == max_auth && winner_objects.insert(object.as_str()) {
                winners.push((object.clone(), fact_id.clone()));
            }
        }
        let (until_epoch, until_valid_from) = match epochs.get(i + 1) {
            Some((next_epoch, next_valid, _)) => (Some(*next_epoch), Some(next_valid.clone())),
            None => (None, None),
        };
        intervals.push(Interval {
            epoch: *epoch,
            valid_from: valid_from.clone(),
            until_epoch,
            until_valid_from,
            winners,
        });
    }
    // Project each row at the requested instant. Assertion-carrying rows can
    // span several epochs (cross-date reconfirmations fold into one row), so
    // a single durable status per row cannot express "conflicted in January,
    // active since February". The projection is therefore pointwise in
    // as_of: the row is visible exactly when it participates in the interval
    // containing as_of, with the participation status of THAT interval and
    // the validity boundaries of the unbroken clean chain surrounding it.
    // This reproduces the write-time row-per-interval behavior precisely:
    // in-order stores (where rows never span epochs) project identically.
    let containing = intervals.iter().position(|iv| {
        iv.epoch <= as_of_epoch && iv.until_epoch.is_none_or(|until| as_of_epoch < until)
    });
    // Conflicted-interval structure is a property of the slot timeline, not
    // of any row: computed exactly once per slot instead of once per row.
    let conflicted: Vec<bool> = intervals
        .iter()
        .map(|iv| {
            let keys: HashSet<&String> = iv.winners.iter().map(|(o, _)| o).collect();
            keys.len() > 1
        })
        .collect();
    for &member in members {
        let fact = &mut facts[member];
        let object_key = object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text);
        let participates = |i: usize| {
            intervals[i].winners.iter().any(|(o, fid)| o == &object_key && fid == &fact.fact_id)
        };
        let collapse = |fact: &mut FactRow| {
            fact.valid_until = Some(fact.valid_from.clone());
            fact.valid_until_epoch = Some(fact.valid_from_epoch);
            fact.status = "superseded".to_string();
        };
        let Some(center) = containing else {
            collapse(fact);
            continue;
        };
        if !participates(center) {
            collapse(fact);
            continue;
        }
        // Extend the chain backward and forward through consecutive
        // participations; conflicted intervals are hard boundaries in both
        // directions (the conflicted interval itself is included).
        let mut first = center;
        while first > 0 && participates(first - 1) && !conflicted[first] && !conflicted[first - 1] {
            first -= 1;
        }
        let mut last = center;
        while last + 1 < intervals.len() && participates(last + 1) && !conflicted[last] && !conflicted[last + 1] {
            last += 1;
        }
        fact.valid_from = intervals[first].valid_from.clone();
        fact.valid_from_epoch = intervals[first].epoch;
        fact.valid_until = intervals[last].until_valid_from.clone();
        fact.valid_until_epoch = intervals[last].until_epoch;
        fact.status = if conflicted[center] {
            "conflicted".to_string()
        } else if intervals[last].until_epoch.is_some() {
            "superseded".to_string()
        } else {
            "active".to_string()
        };
    }
}

/// Per-fact assertion-derived readout produced by `project_assertion_state`:
/// caller-visible citation backing, tags and support pairs computed strictly
/// from the complete conjunctive groups of currently eligible assertions.
pub(crate) struct FactAssertionProjection {
    pub backing: Vec<(String, String)>,
    pub tags: Vec<String>,
    /// True when the as_of projection carries a different object entity
    /// enrichment than the durable write-time row — the baked union
    /// embedding may then contain a revoked entity name and must never be
    /// reused for dense recall.
    pub object_enrichment_withdrawn: bool,
}

/// Assertion-backed truth maintenance entry point (M3.6-C). For every fact
/// carrying assertion rows this recomputes evidentiary force from complete
/// conjunctive support groups of caller-eligible assertions and rewrites the
/// row's temporal/status fields IN PLACE with the deterministic effective
/// state — singleton slots by cross-row valid-time timeline, memberships and
/// episodes by earliest eligible onset — making the visible projection
/// insertion-order independent by construction. Facts with zero assertion
/// rows are left untouched for the legacy fallback path. The caller passes
/// the same `eligible` revision map it will use for belief resolution, so
/// projection and resolution can never disagree about evidentiary force.
pub(crate) fn project_assertion_state(
    store: &Store,
    facts: &mut [FactRow],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    as_of_epoch: i64,
) -> Result<AssertionReadout, StoreError> {
    let all_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
    let mut readout = AssertionReadout {
        retractions: super::feedback::load_retractions(store)?,
        preload: EvidencePreload::load(store, &all_ids)?,
        ..AssertionReadout::default()
    };
    let assertions_map = assertions_by_fact(store, &all_ids)?;
    if assertions_map.is_empty() {
        return Ok(readout);
    }
    let all_assertion_ids: Vec<String> = assertions_map
        .values()
        .flatten()
        .map(|a| a.assertion_id.clone())
        .collect();
    let group_rows = support_groups_by_assertion(store, &all_assertion_ids)?;
    let passage_ids: Vec<String> = group_rows
        .values()
        .flatten()
        .map(|(_, passage, _, _)| passage.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let citation_keys = existing_citation_keys(store, &passage_ids)?;

    // Per-fact eligible assertion lists with their complete-group backing.
    // Owner-retracted facts have no eligible assertions at all: the
    // withdrawal precedes projection, so a retracted belief can never win
    // its slot, sponsor a dependent or anchor an alert pair, and revoking
    // the retraction's shadow is what lets superseded history heal back.
    let mut eligible_map: HashMap<String, Vec<EligibleAssertion<'_>>> = HashMap::new();
    for (fact_id, assertions) in &assertions_map {
        if readout.retractions.contains(fact_id) {
            continue;
        }
        let list = eligible_assertions(assertions, &group_rows, eligible, &citation_keys);
        if !list.is_empty() {
            eligible_map.insert(fact_id.clone(), list);
        }
    }

    // Capture durable write-time enrichment BEFORE projection mutates it:
    // the delta drives the stale dense-vector oracle downstream (a revoked
    // enrichment must never survive inside the baked union embedding).
    let mut durable_enrichment: HashMap<String, Option<String>> = HashMap::new();
    for fact in facts.iter() {
        durable_enrichment.insert(fact.fact_id.clone(), fact.object_entity_id.clone());
    }

    // E9 provenance projection: object entity enrichment is assertion-derived
    // metadata, never durable write-time fact content. Project each fact's
    // object_entity_id strictly from its surviving eligible assertions valid
    // on or before as_of — deterministically the earliest such assertion
    // carrying an entity link — so revoking an object-enriching assertion
    // restores the literal identity the surviving evidence actually grounds,
    // and a FUTURE enrichment never leaks backward into historical reads.
    // Rows whose earliest assertion postdates as_of fall back to the
    // unrestricted projection; they are collapsed at this as_of anyway.
    for fact in facts.iter_mut() {
        if !assertions_map.contains_key(&fact.fact_id) {
            continue;
        }
        let projected = eligible_map.get(&fact.fact_id).and_then(|list| {
            let mut ordered: Vec<&&AssertionRow> = list.iter().map(|(a, _)| a).collect();
            ordered.sort_by_key(|a| (a.valid_from_epoch, a.assertion_id.clone()));
            let before: Vec<&&AssertionRow> = ordered.iter().copied().filter(|a| a.valid_from_epoch <= as_of_epoch).collect();
            let source: Vec<&&AssertionRow> = if before.is_empty() { ordered.clone() } else { before };
            source.iter().find_map(|a| a.object_entity_id.clone())
        });
        fact.object_entity_id = projected;
    }

    // Capture write-time interval shape before mutation: the staleness tier
    // of a row closed by the write-time timeline is "archived" purely as a
    // consequence of that closing. When the assertion projection reopens the
    // interval (evidence visible at this as_of does not close it), the tier
    // must reopen with it — while age-based archiving of rows that were
    // already open at write time is genuine lifecycle state and is kept.
    let mut originally_closed: HashSet<String> = HashSet::new();
    for fact in facts.iter() {
        if fact.valid_until_epoch.is_some() {
            originally_closed.insert(fact.fact_id.clone());
        }
    }

    // Singleton slots: cross-row valid-time timeline per claim slot. Slot
    // membership is indexed ONCE in O(N) — per-slot recomputation then
    // touches exactly the rows of that slot instead of rescanning every
    // fact for every slot.
    let mut slot_set: HashSet<String> = HashSet::new();
    for fact in facts.iter() {
        if fact.slot_cardinality == "single" && assertions_map.contains_key(&fact.fact_id) {
            slot_set.insert(fact.claim_slot.clone());
        }
    }
    let mut singleton_slots: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, fact) in facts.iter().enumerate() {
        if fact.slot_cardinality == "single" && slot_set.contains(&fact.claim_slot) {
            singleton_slots.entry(fact.claim_slot.clone()).or_default().push(idx);
        }
    }
    let mut slot_order: Vec<String> = singleton_slots.keys().cloned().collect();
    slot_order.sort_unstable();
    let mut legacy_ok: HashMap<String, bool> = HashMap::new();
    for fact in facts.iter() {
        if assertions_map.contains_key(&fact.fact_id) {
            continue;
        }
        let ok = !readout.retractions.contains(&fact.fact_id)
            && !readout.preload.legacy_citations(&fact.fact_id, eligible).is_empty();
        legacy_ok.insert(fact.fact_id.clone(), ok);
    }
    for slot in slot_order {
        let members = singleton_slots[&slot].clone();
        recompute_singleton_slot(facts, &members, &eligible_map, &legacy_ok, as_of_epoch);
    }
    for fact in facts.iter_mut() {
        if !assertions_map.contains_key(&fact.fact_id) {
            continue;
        }
        if fact.slot_cardinality == "multi" {
            match eligible_map.get(&fact.fact_id) {
                Some(list) if !list.is_empty() => {
                    // Memberships/episodes: effective onset is the earliest
                    // currently eligible assertion of the fact itself.
                    // Revoking the earliest supporting evidence shifts onset
                    // forward automatically; independent corroboration never
                    // lets it move backward.
                    if let Some((earliest, _)) = list.iter().min_by_key(|(a, _)| (a.valid_from_epoch, a.assertion_id.clone())) {
                        fact.valid_from = earliest.valid_from.clone();
                        fact.valid_from_epoch = earliest.valid_from_epoch;
                    }
                }
                _ => {
                    // Assertions exist but none are eligible: the belief is
                    // unsupported-or-revoked everywhere — collapse the row so
                    // valid-time containment can never pass for it.
                    fact.valid_until = Some(fact.valid_from.clone());
                    fact.valid_until_epoch = Some(fact.valid_from_epoch);
                    fact.status = "superseded".to_string();
                }
            }
        } else if !eligible_map.contains_key(&fact.fact_id) && fact.valid_until_epoch != Some(fact.valid_from_epoch) {
            // Singleton rows whose assertions are all ineligible: same
            // fail-closed collapse (slot recomputation only covers rows in
            // slots with at least one winner).
            fact.valid_until = Some(fact.valid_from.clone());
            fact.valid_until_epoch = Some(fact.valid_from_epoch);
            fact.status = "superseded".to_string();
        }
    }
    // Readout per backed fact: backing pairs and tag union of its eligible
    // assertions, TIME-BOUNDED to as_of. Assertions valid after as_of never
    // leak their citations or tags backward into historical reads. For a
    // singleton row currently valid at as_of the window tightens further to
    // the row's projected unbroken interval chain, so a post-interruption
    // return (Paris in January AND again in March, merged into one row)
    // contributes only the evidence of the chain segment governing as_of.
    // Facts with no eligible assertions get an empty backing entry —
    // marking them assertion-governed so the legacy support union can never
    // resurrect evidence the assertion layer withdrew.
    // O(1) row lookups for the readout pass: one index over the fact slice
    // replaces the per-row linear scans.
    let by_fact_id: HashMap<&str, usize> = facts
        .iter()
        .enumerate()
        .map(|(i, f)| (f.fact_id.as_str(), i))
        .collect();
    for (fact_id, assertions) in &assertions_map {
        let mut backing: Vec<(String, String)> = Vec::new();
        let mut backing_seen: HashSet<(String, String)> = HashSet::new();
        let mut tag_union: Vec<String> = Vec::new();
        let mut tag_seen: HashSet<String> = HashSet::new();
        if let Some(list) = eligible_map.get(fact_id) {
            let fact_row = by_fact_id.get(fact_id.as_str()).map(|&i| &facts[i]);
            let interval_bound = fact_row.and_then(|f| {
                let currently_valid = f.slot_cardinality == "single"
                    && valid_time_contains(f, as_of_epoch)
                    && f.valid_until_epoch != Some(f.valid_from_epoch);
                currently_valid.then_some((f.valid_from_epoch, f.valid_until_epoch))
            });
            for (assertion, pairs) in list {
                if assertion.valid_from_epoch > as_of_epoch {
                    continue;
                }
                if let Some((start, end)) = interval_bound {
                    if assertion.valid_from_epoch < start || end.is_some_and(|e| assertion.valid_from_epoch >= e) {
                        continue;
                    }
                }
                for pair in pairs {
                    if backing_seen.insert(pair.clone()) {
                        backing.push(pair.clone());
                    }
                }
                for tag in &assertion.tags {
                    if tag_seen.insert(tag.clone()) {
                        tag_union.push(tag.clone());
                    }
                }
            }
        }
        let projected_enrichment = by_fact_id
            .get(fact_id.as_str())
            .and_then(|&i| facts[i].object_entity_id.clone());
        let withdrawn = durable_enrichment.get(fact_id).cloned().unwrap_or(None) != projected_enrichment;
        let _ = assertions;
        readout.facts.insert(
            fact_id.clone(),
            FactAssertionProjection {
                backing,
                tags: normalize_tags(&tag_union),
                object_enrichment_withdrawn: withdrawn,
            },
        );
    }

    // Reconcile staleness tiers with the recomputed interval structure:
    // closed effective intervals are archived history; open effective
    // intervals keep the lifecycle tier of rows that were already open at
    // write time, while rows whose write-time closing alone archived them
    // become hot again when the projection reopens their interval.
    for fact in facts.iter_mut() {
        if !assertions_map.contains_key(&fact.fact_id) {
            continue;
        }
        if fact.valid_until_epoch.is_some() {
            fact.staleness_tier = "archived".to_string();
        } else if originally_closed.contains(&fact.fact_id) && fact.staleness_tier == "archived" {
            fact.staleness_tier = "hot".to_string();
        }
    }
    Ok(readout)
}

/// Per-fact projection results keyed by fact id. Presence in the map marks
/// the fact as assertion-governed; absence means the legacy fallback applies.
#[derive(Default)]
pub(crate) struct AssertionReadout {
    pub facts: HashMap<String, FactAssertionProjection>,
    /// Owner retracted fact ids, loaded BEFORE projection so withdrawn
    /// beliefs never participate as winners, premises or alert endpoints.
    pub retractions: HashSet<String>,
    /// Shared legacy-support preload reused by evidence evaluation, alert
    /// pairing and belief resolution (one constant-cost bulk load per read).
    pub preload: EvidencePreload,
}

/// Shared deterministic belief resolution. Input rows must cover COMPLETE
/// logical slots (project, subject_entity_id, predicate) across all scopes —
/// scoped-overlay dominance cannot suppress a base belief it cannot see, so
/// callers that prefilter rows by entity or query relevance before this step
/// resurrect obsolete beliefs. The output applies, in order:
///
/// 1. scope visibility (a differently scoped row is invisible in scoped reads),
/// 2. valid-time containment at as_of,
/// 3. support visibility and citation verification against eligible revisions,
/// 4. scoped-overlay dominance over logical slots for singleton state.
///
/// Staleness (`temporally_visible`) is deliberately NOT applied here: belief
/// truth precedes display freshness, and search needs the pre-staleness set
/// for conflict-mate detection. Consumers apply `temporally_visible` as part
/// of their display projection, keeping search and profiles bit-identical in
/// what they consider true.
/// One bulk preload of legacy support structure for a read: passage/revision
/// backing rows plus the existing citation keys for every referenced passage.
/// Computed exactly once per read path (inside `project_assertion_state`) and
/// reused by evidence evaluation, alert pairing and belief resolution — a
/// legacy assertion-free store therefore costs a constant small number of
/// SQL roundtrips per read regardless of fact count, never two per fact.
#[derive(Default)]
pub(crate) struct EvidencePreload {
    pub supports: HashMap<String, Vec<(String, String)>>,
    pub citation_keys: HashSet<(String, String)>,
}

impl EvidencePreload {
    pub(crate) fn load(store: &Store, fact_ids: &[String]) -> Result<Self, StoreError> {
        let supports = supports_by_fact(store, fact_ids)?;
        let passage_ids: Vec<String> = supports
            .values()
            .flatten()
            .map(|(passage, _)| passage.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let citation_keys = existing_citation_keys(store, &passage_ids)?;
        Ok(Self { supports, citation_keys })
    }

    /// Caller-eligible citation-backed legacy evidence tokens for one fact.
    fn legacy_citations(&self, fact_id: &str, eligible: &HashMap<String, crate::store::RevisionMeta>) -> Vec<String> {
        let mut out = Vec::new();
        for (passage, revision) in self.supports.get(fact_id).into_iter().flatten() {
            if eligible.contains_key(revision) {
                let token = crate::citation::token_for(passage);
                if self.citation_keys.contains(&(passage.clone(), token.clone())) && !out.contains(&token) {
                    out.push(token);
                }
            }
        }
        out
    }
}

/// Citation tokens of a fact's currently caller-eligible evidence, exactly
/// the resolution rule but available for rows that valid-time containment
/// excluded (superseded premises still need citation-backed alerts).
pub(crate) fn fact_evidence_citations(
    fact: &FactRow,
    readout: &AssertionReadout,
    eligible: &HashMap<String, crate::store::RevisionMeta>,
) -> Vec<String> {
    if let Some(projection) = readout.facts.get(&fact.fact_id) {
        let mut out = Vec::new();
        for (passage, _) in &projection.backing {
            let token = crate::citation::token_for(passage);
            if !out.contains(&token) {
                out.push(token);
            }
        }
        return out;
    }
    readout.preload.legacy_citations(&fact.fact_id, eligible)
}

/// Per-fact surviving-evidence oracle for edge evaluation: true iff any
/// caller-eligible, non-revoked citation-backed evidence supports the fact
/// at this as_of (assertion backing or legacy visible citations). Retracted
/// facts never carry surviving evidence: the owner's withdrawal precedes
/// every downstream truth computation.
fn evidence_ok_map(
    facts: &[FactRow],
    readout: &AssertionReadout,
    eligible: &HashMap<String, crate::store::RevisionMeta>,
) -> HashMap<String, bool> {
    let mut out = HashMap::new();
    for fact in facts {
        let ok = !readout.retractions.contains(&fact.fact_id)
            && !fact_evidence_citations(fact, readout, eligible).is_empty();
        out.insert(fact.fact_id.clone(), ok);
    }
    out
}

/// One captured superseded-premise alert pair, resolved during the locked
/// snapshot phase. Query matching itself is pure and happens in `rank`.
pub(crate) struct AlertPairCapture {
    pub superseded_fact_id: String,
    pub subject: String,
    pub predicate: String,
    pub superseded_object: String,
    pub superseded_valid_from: String,
    pub superseded_valid_until: Option<String>,
    pub superseded_citations: Vec<String>,
    pub current_fact_id: String,
    pub current_object: String,
    pub current_valid_from: String,
    pub current_citations: Vec<String>,
    pub reason: String,
}

/// Apply deterministic edge effects to the post-projection rows and capture
/// the citation-backed superseded-premise alert pairs. Both consumers of
/// belief resolution (search and profiles) share this step so truth can
/// never disagree between them.
pub(crate) fn evaluate_and_apply_edges(
    facts: &mut [FactRow],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    as_of_epoch: i64,
    readout: &AssertionReadout,
    scope: &str,
    all_edges: &[super::edges::FactEdgeRow],
) -> Result<Vec<AlertPairCapture>, StoreError> {
    let edges = super::edges::valid_edges(all_edges.to_vec(), eligible);
    // Retractions were already applied upstream: `project_assertion_state`
    // excluded retracted facts from eligible assertions and legacy evidence,
    // and `evidence_ok_map` treats them as evidence-free — so edge evaluation
    // here already sees a retracted premise as dead, a retracted correction
    // as inert and a retracted contradiction side as withdrawn.
    let evidence_ok = evidence_ok_map(facts, readout, eligible);
    let evaluation = super::edges::evaluate_edges(&edges, facts, &evidence_ok, as_of_epoch);
    let retractions = &readout.retractions;

    // Effect application order: owner retraction withdrawal, correction
    // suppression (valid-time), dependency statuses, then explicit
    // contradiction marking.
    for fact in facts.iter_mut() {
        if retractions.contains(&fact.fact_id) {
            fact.valid_until = Some(fact.valid_from.clone());
            fact.valid_until_epoch = Some(fact.valid_from_epoch);
            fact.status = "retracted".to_string();
        }
    }
    for fact in facts.iter_mut() {
        if evaluation.corrected.contains(&fact.fact_id) && valid_time_contains(fact, as_of_epoch) {
            fact.valid_until = Some(fact.valid_from.clone());
            fact.valid_until_epoch = Some(fact.valid_from_epoch);
            fact.status = "superseded".to_string();
        }
        if let Some(status) = evaluation.status_overrides.get(&fact.fact_id) {
            fact.status = status.clone();
        }
        if evaluation.contradicted.contains(&fact.fact_id) && matches!(fact.status.as_str(), "active" | "conflicted") {
            fact.status = "conflicted".to_string();
        }
    }

    // Superseded-premise alert pairs, pointwise in as_of and scope-safe.
    // A row valid at as_of — including a singleton stamped chain-level
    // "superseded" whose interval still CONTAINS as_of — is truth at as_of,
    // never an outdated premise. Scope rules mirror belief visibility: in
    // scoped reads only compatible rows pair; in unscoped reads rows pair
    // strictly within their durable claim_slot so a scoped belief never
    // cross-contaminates another scope's alerts. Private or revoked
    // premises are invisible here exactly as everywhere else.
    let scope_visible = |row: &FactRow| {
        scope.is_empty() || row.scope.is_empty() || row.scope.eq_ignore_ascii_case(scope)
    };
    let active_at_asof = |row: &FactRow| {
        valid_time_contains(row, as_of_epoch)
            && matches!(row.status.as_str(), "active" | "conflicted" | "superseded")
            && evidence_ok.get(&row.fact_id).copied().unwrap_or(false)
    };
    let mut active_slots: HashMap<(String, String, String), Vec<&FactRow>> = HashMap::new();
    for fact in facts.iter() {
        if fact.slot_cardinality == "single" && scope_visible(fact) && active_at_asof(fact) {
            active_slots.entry(logical_slot(fact)).or_default().push(fact);
        }
    }
    let mut pairs = Vec::new();
    for fact in facts.iter() {
        if fact.slot_cardinality != "single" || !evidence_ok.get(&fact.fact_id).copied().unwrap_or(false) {
            continue;
        }
        if !scope_visible(fact) {
            continue;
        }
        // Rows valid at as_of are current truth at as_of, never outdated
        // premises — regardless of their chain-level status stamp.
        if active_at_asof(fact) {
            continue;
        }
        // Future facts are not superseded at all: their interval has not
        // even started at as_of, so there is nothing to warn about.
        if fact.valid_from_epoch > as_of_epoch {
            continue;
        }
        let winners: Vec<&&FactRow> = active_slots
            .get(&logical_slot(fact))
            .map(|rows| {
                rows.iter()
                    .filter(|row| {
                        row.fact_id != fact.fact_id
                            // Unscoped reads pair strictly within the durable
                            // claim_slot: cross-scope pairings would leak one
                            // scope's truth maintenance into another's alerts.
                            && (!scope.is_empty() || row.claim_slot == fact.claim_slot)
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Winner selection mirrors belief dominance exactly: scope specificity
        // breaks ties the same way resolve_visible_beliefs does, so a scoped
        // correction sharing valid_from with the unscoped base row is the
        // current truth in its own scope's alerts.
        let Some(winner) = winners.iter().max_by_key(|row| (dominance_key(row, scope), row.fact_id.as_str())) else {
            continue;
        };
        // A premise is outdated only when its replacement is not older than
        // the premise itself (or the row was explicitly corrected) — a
        // future-dated belief can never retroactively supersede the past.
        if fact.valid_from_epoch > winner.valid_from_epoch && !evaluation.corrected.contains(&fact.fact_id) {
            continue;
        }
        // A superseded row whose object identity matches the current winner
        // is not an outdated premise — the belief content is current truth
        // again (interrupted-validity restoration), so pairing it would cry
        // wolf on every correct answer.
        if super::object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text)
            == super::object_identity_key(winner.object_entity_id.as_deref(), &winner.object_text)
        {
            continue;
        }
        let superseded_citations = fact_evidence_citations(fact, readout, eligible);
        let current_citations = fact_evidence_citations(winner, readout, eligible);
        if superseded_citations.is_empty() || current_citations.is_empty() {
            continue;
        }
        pairs.push(AlertPairCapture {
            superseded_fact_id: fact.fact_id.clone(),
            subject: fact.subject_entity_id.clone(),
            predicate: fact.predicate.clone(),
            superseded_object: fact.object_text.clone(),
            superseded_valid_from: fact.valid_from.clone(),
            superseded_valid_until: Some(winner.valid_from.clone()),
            superseded_citations,
            current_fact_id: winner.fact_id.clone(),
            current_object: winner.object_text.clone(),
            current_valid_from: winner.valid_from.clone(),
            current_citations,
            reason: if evaluation.stale_premises.contains(&fact.fact_id) {
                "stale_dependency".to_string()
            } else {
                "superseded_premise".to_string()
            },
        });
    }
    Ok(pairs)
}

pub(crate) fn resolve_visible_beliefs<'a>(
    store: &Store,
    facts: &'a [FactRow],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    as_of_epoch: i64,
    scope: &str,
    readout: &AssertionReadout,
) -> Result<Vec<BeliefRow<'a>>, StoreError> {
    let all_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
    // Legacy support structure rides on the shared per-read preload computed
    // inside `project_assertion_state` — zero additional SQL roundtrips here.
    let support_rows = &readout.preload.supports;
    let citation_keys = &readout.preload.citation_keys;
    // A provenance row suppresses legacy fallback even if *all* of its
    // contributing revisions are hidden. Never project the durable tag union.
    let mut tags = HashMap::<String, Vec<String>>::new();
    for ids in all_ids.chunks(500) {
        let marks = vec!["?"; ids.len()].join(",");
        let mut stmt = store.conn.prepare(&format!(
            "SELECT fact_id, revision, tag FROM fact_revision_tags WHERE fact_id IN ({marks})"
        ))?;
        let mut rows = stmt.query(rusqlite::params_from_iter(ids))?;
        while let Some(row) = rows.next()? {
            let visible = tags.entry(row.get(0)?).or_default();
            if eligible.contains_key(&row.get::<_, String>(1)?) {
                visible.push(row.get(2)?);
            }
        }
    }
    let mut valid_rows: Vec<BeliefRow> = Vec::new();
    for fact in facts {
        if !scope.is_empty() && !fact.scope.is_empty() && !fact.scope.eq_ignore_ascii_case(scope) {
            continue;
        }
        if !valid_time_contains(fact, as_of_epoch) {
            continue;
        }
        let mut citations = Vec::new();
        let mut assertion_rows = Vec::new();
        let mut visible_tags: Option<Vec<String>> = None;
        if let Some(projection) = readout.facts.get(&fact.fact_id) {
            // Assertion-governed rows: citations, tags and assertion time
            // were computed strictly from the complete groups of currently
            // eligible assertions. An assertion with zero complete groups
            // contributes nothing — joint evidence fails closed as a unit.
            for (passage, revision) in &projection.backing {
                assertion_rows.push((passage.clone(), revision.clone()));
                let token = crate::citation::token_for(passage);
                if !citations.contains(&token) {
                    citations.push(token);
                }
            }
            visible_tags = Some(projection.tags.clone());
        } else if let Some(rows) = support_rows.get(&fact.fact_id) {
            for (passage, revision) in rows {
                if eligible.contains_key(revision) {
                    assertion_rows.push((passage.clone(), revision.clone()));
                    let token = crate::citation::token_for(passage);
                    if citation_keys.contains(&(passage.clone(), token.clone())) && !citations.contains(&token) {
                        citations.push(token);
                    }
                }
            }
        }
        if citations.is_empty() {
            continue;
        }
        valid_rows.push(BeliefRow {
            asserted_at: assertion_time_for_supports(&assertion_rows, eligible, &fact.valid_from),
            citations,
            tags: visible_tags.unwrap_or_else(|| {
                tags.remove(&fact.fact_id).map(|v| normalize_tags(&v)).unwrap_or_else(|| fact.tags.clone())
            }),
            fact,
        });
    }

    // Scoped-overlay dominance: within one scoped read, a scoped correction
    // is a partial override of the unscoped base belief in the same logical
    // slot. The dominance comparison ignores query relevance and display
    // staleness entirely — an archived correction still suppresses the older
    // base belief.
    if scope.is_empty() {
        return Ok(valid_rows);
    }
    let mut overlay_best: HashMap<(String, String, String), (i64, i64, i64)> = HashMap::new();
    for row in &valid_rows {
        if row.fact.slot_cardinality != "single" {
            continue;
        }
        let key = logical_slot(row.fact);
        let dominance = dominance_key(row.fact, scope);
        overlay_best
            .entry(key)
            .and_modify(|old| {
                if dominance > *old {
                    *old = dominance;
                }
            })
            .or_insert(dominance);
    }
    Ok(valid_rows
        .into_iter()
        .filter(|row| {
            row.fact.slot_cardinality != "single"
                || overlay_best
                    .get(&logical_slot(row.fact))
                    .is_none_or(|best_key| dominance_key(row.fact, scope) == *best_key)
        })
        .collect())
}

/// One logical fact slot: (project, subject_entity_id, predicate). Scope is
/// deliberately excluded — loading by this triple covers every scoped copy
/// of the claim, which scoped-overlay dominance requires.
pub(crate) type FactSlot = (String, String, String);

/// Bounded truth-affecting edge closure over fact slots. Starting from the
/// caller-supplied initial slots (always loaded in full — they are the query
/// target), expansion follows only truth-affecting edge directions:
/// `depends_on` outgoing (dependent -> premise), `corrects` in both
/// directions (so chained corrections resolve) and `contradicts` in both
/// directions. Informational `related_to` edges never expand the closure.
///
/// Bounds: expansion depth is capped at MAX_EDGE_DEPTH edge hops and the
/// number of expansion-loaded rows at MAX_EDGE_VISITED. The caps are
/// fail-closed by construction: a premise whose slot could not be loaded is
/// simply absent from the row set, so edge evaluation treats it as dead and
/// the dependent degrades to needs_recheck — never silently active.
pub(crate) fn expand_slots_with_edge_closure(store: &Store, initial_slots: HashSet<FactSlot>, edges: &[super::edges::FactEdgeRow]) -> Result<Vec<FactRow>, StoreError> {
    let mut adjacency: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in edges {
        match edge.edge_type.as_str() {
            "depends_on" => adjacency
                .entry(edge.from_fact_id.as_str())
                .or_default()
                .push(edge.to_fact_id.as_str()),
            "corrects" | "contradicts" => {
                adjacency
                    .entry(edge.from_fact_id.as_str())
                    .or_default()
                    .push(edge.to_fact_id.as_str());
                adjacency
                    .entry(edge.to_fact_id.as_str())
                    .or_default()
                    .push(edge.from_fact_id.as_str());
            }
            _ => {}
        }
    }
    for targets in adjacency.values_mut() {
        targets.sort_unstable();
        targets.dedup();
    }

    // SCC condensation over the truth-affecting graph, exactly mirroring
    // eval_depends: closure depth is measured in CONDENSED hops, so members
    // of one dependency ring (any size) sit at condensed depth 0 relative to
    // each other and materialize completely, while acyclic chains — whose
    // SCCs are all singletons — still stop strictly at MAX_EDGE_DEPTH.
    let mut scc_nodes: Vec<&str> = Vec::new();
    {
        let mut seen = HashSet::new();
        for (from, targets) in &adjacency {
            if seen.insert(*from) {
                scc_nodes.push(from);
            }
            for to in targets {
                if seen.insert(*to) {
                    scc_nodes.push(to);
                }
            }
        }
        scc_nodes.sort_unstable();
    }
    let closure_sccs = super::edges::tarjan_scc(&scc_nodes, &adjacency);
    let mut closure_scc_of: HashMap<&str, usize> = HashMap::new();
    for (idx, members) in closure_sccs.iter().enumerate() {
        for member in members {
            closure_scc_of.insert(member, idx);
        }
    }
    let condensed_step = |from: &str, to: &str| -> usize {
        match (closure_scc_of.get(from), closure_scc_of.get(to)) {
            (Some(a), Some(b)) if a == b => 0,
            _ => 1,
        }
    };

    let mut facts: Vec<FactRow> = Vec::new();
    // Persistent across rounds: re-scanning already-loaded rows is pure
    // waste in dense graphs.
    let mut loaded: HashSet<String> = HashSet::new();
    let mut loaded_slots: HashSet<FactSlot> = HashSet::new();
    let mut visited_facts: HashSet<String> = HashSet::new();
    let mut depth_of: HashMap<String, usize> = HashMap::new();
    // Depth is a property of the SLOT, not of the individual row that
    // discovered it: every row loaded from an expanded slot inherits that
    // slot's depth, so a sibling fact sharing the slot can never reset its
    // own depth to 0 and bypass MAX_EDGE_DEPTH through slot-mate expansion.
    let mut slot_depth: HashMap<FactSlot, usize> = initial_slots.iter().map(|slot| (slot.clone(), 0usize)).collect();
    let mut expansion_loaded = 0usize;
    let mut initial_loaded = 0usize;
    let mut frontier: HashSet<FactSlot> = initial_slots;
    let mut first_round = true;
    let slot_sql = format!("SELECT {FACT_COLUMNS} FROM facts
        WHERE project = ?1 AND subject_entity_id = ?2 AND predicate = ?3");
    let mut slot_stmt = store.conn.prepare(&slot_sql)?;
    while !frontier.is_empty() {
        let batch: Vec<FactSlot> = frontier.drain().collect();
        let initial_round = first_round;
        // Pre-materialization breadth guard: the initial target surface is
        // always loaded in full, but an expansion frontier that would push
        // discovery past the breadth cap is never scanned — one frontier
        // decision, zero excess SQL on wide single-frontier hubs.
        if !initial_round {
            let breadth_cap = initial_loaded
                .saturating_mul(super::edges::MAX_EDGE_VISITED)
                .clamp(super::edges::MAX_EDGE_VISITED, 4096);
            if expansion_loaded + batch.len() > breadth_cap {
                break;
            }
        }
        let mut round_new: Vec<String> = Vec::new();
        for slot in batch {
            if !loaded_slots.insert(slot.clone()) {
                continue;
            }
            let depth = slot_depth.get(&slot).copied().unwrap_or(0);
            for row in slot_stmt.query_map(slot.clone(), fact_from_row)? {
                let row = row?;
                if loaded.insert(row.fact_id.clone()) {
                    depth_of
                        .entry(row.fact_id.clone())
                        .and_modify(|d| *d = (*d).min(depth))
                        .or_insert(depth);
                    round_new.push(row.fact_id.clone());
                    if !initial_round {
                        expansion_loaded += 1;
                    }
                    facts.push(row);
                }
            }
        }
        if initial_round {
            initial_loaded = round_new.len();
        }
        first_round = false;
        if round_new.is_empty() {
            continue;
        }
        // Collect the expandable neighborhood in one batch: endpoint slot
        // lookups are chunked IN queries, never one round-trip per neighbor.
        // Depth is measured in CONDENSED SCC hops: intra-ring edges cost 0,
        // so closed dependency rings of any size materialize completely at
        // depth 0 while acyclic chains stop strictly at MAX_EDGE_DEPTH —
        // exactly the depth semantics eval_depends enforces.
        let mut neighbor_depth: HashMap<String, usize> = HashMap::new();
        for fact_id in &round_new {
            if !visited_facts.insert(fact_id.clone()) {
                continue;
            }
            let depth = depth_of.get(fact_id).copied().unwrap_or(0);
            if depth >= super::edges::MAX_EDGE_DEPTH {
                continue;
            }
            for neighbor in adjacency.get(fact_id.as_str()).into_iter().flatten() {
                if visited_facts.contains(*neighbor) {
                    continue;
                }
                let step = condensed_step(fact_id, neighbor);
                let entry = neighbor_depth.entry((*neighbor).to_string()).or_insert(depth + step);
                *entry = (*entry).min(depth + step);
            }
        }
        let mut neighbors: Vec<String> = neighbor_depth.keys().cloned().collect();
        neighbors.sort_unstable();
        for chunk in neighbors.chunks(500) {
            let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT fact_id, project, subject_entity_id, predicate FROM facts WHERE fact_id IN ({marks})"
            );
            let mut stmt = store.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
            })?;
            for row in rows {
                let (fact_id, project, subject, predicate) = row?;
                let depth = neighbor_depth[&fact_id];
                depth_of
                    .entry(fact_id.clone())
                    .and_modify(|d| *d = (*d).min(depth))
                    .or_insert(depth);
                let slot = (project, subject, predicate);
                slot_depth
                    .entry(slot.clone())
                    .and_modify(|d| *d = (*d).min(depth))
                    .or_insert(depth);
                frontier.insert(slot);
            }
        }
    }
    facts.sort_unstable_by(|a, b| a.fact_id.cmp(&b.fact_id));
    facts.dedup_by(|a, b| a.fact_id == b.fact_id);
    Ok(facts)
}

pub(crate) fn load_all_facts(store: &Store) -> Result<Vec<FactRow>, StoreError> {
    // Fact visibility is deliberately support-derived rather than a second
    // fact-level audience/project policy. Recall therefore starts from durable
    // rows globally, but the authoritative support filter is evaluated before
    // any BM25/dense truncation below.
    let sql = format!("SELECT {FACT_COLUMNS} FROM facts ORDER BY fact_id");
    let mut stmt = store.conn.prepare(&sql)?;
    let rows = stmt.query_map([], fact_from_row)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

pub(crate) fn supports_by_fact(store: &Store, fact_ids: &[String]) -> Result<HashMap<String, Vec<(String, String)>>, StoreError> {
    let mut out: HashMap<String, Vec<(String, String)>> = HashMap::new();
    if fact_ids.is_empty() {
        return Ok(out);
    }
    // SQLite caps bound variables (commonly 32,766). Fact reads scale with the
    // whole durable store rather than top_k, so chunk the IN lookup instead of
    // letting large memory stores fail once they cross that implementation
    // limit. Each fact belongs to exactly one chunk, preserving per-fact
    // passage ordering while keeping the aggregate map complete.
    for chunk in fact_ids.chunks(500) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT fs.fact_id, fs.passage_id, p.revision FROM fact_supports fs
             JOIN passages p ON p.id = fs.passage_id WHERE fs.fact_id IN ({marks})
             ORDER BY fs.fact_id, fs.passage_id"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })?;
        for row in rows {
            let (fact, passage, revision) = row?;
            out.entry(fact).or_default().push((passage, revision));
        }
    }
    Ok(out)
}

pub(crate) fn existing_citation_keys(store: &Store, passage_ids: &[String]) -> Result<HashSet<(String, String)>, StoreError> {
    let mut out = HashSet::new();
    if passage_ids.is_empty() {
        return Ok(out);
    }
    for chunk in passage_ids.chunks(500) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT passage_id, token FROM citations WHERE passage_id IN ({marks})"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            out.insert(row?);
        }
    }
    Ok(out)
}

pub(crate) fn entity_names(store: &Store, ids: &[String]) -> Result<HashMap<String, String>, StoreError> {
    let mut unique: Vec<String> = ids.to_vec();
    unique.sort();
    unique.dedup();
    let mut out = HashMap::new();
    for chunk in unique.chunks(500) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT entity_id, canonical_name FROM entities WHERE entity_id IN ({marks})");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, name) = row?;
            out.insert(id, name);
        }
    }
    for id in &unique {
        if !out.contains_key(id) {
            return Err(invalid_fact(format!("entity {id} referenced by fact is missing")));
        }
    }
    Ok(out)
}

pub(crate) fn logical_slot(fact: &FactRow) -> (String, String, String) {
    // Scope is intentionally excluded: scoped beliefs are overlays of the same
    // logical claim, not independent truths. The stored claim_slot retains its
    // durable scope suffix for write-time exact-slot lineage and auditing.
    (fact.project.clone(), fact.subject_entity_id.clone(), fact.predicate.clone())
}

fn preference_profile_fact(fact: &FactRow) -> bool {
    let predicate = fact.predicate.replace('_', " ").to_ascii_lowercase();
    let object = fact.object_text.to_ascii_lowercase();
    const PROFILE_CUES: &[&str] = &[
        "preference", "prefer", "favorite", "favourite", "hobby", "hobbies", "interest",
        "trait", "personality", "career", "job", "occupation", "goal", "aspiration",
        "value", "values", "belief", "like", "love", "enjoy", "passion", "talent", "skill",
    ];
    PROFILE_CUES.iter().any(|cue| predicate.contains(cue) || object.contains(cue))
}

pub(crate) fn dominance_key(fact: &FactRow, scope: &str) -> (i64, i64, i64) {
    // Within one scoped read, scope specificity is the final tie-breaker: a
    // scoped correction is a partial override of the unscoped base belief,
    // not an equally general simultaneous claim. Facts in the exact same
    // scope still tie, so equal-time contradictions remain conflicts.
    let scoped_override = usize::from(
        !scope.is_empty() && !fact.scope.is_empty() && fact.scope.eq_ignore_ascii_case(scope),
    ) as i64;
    (fact.valid_from_epoch, fact.authority, scoped_override)
}

pub(crate) fn valid_time_contains(fact: &FactRow, as_of_epoch: i64) -> bool {
    if fact.valid_from_epoch > as_of_epoch {
        return false;
    }
    if let Some(until) = fact.valid_until_epoch {
        if as_of_epoch >= until {
            return false;
        }
    }
    true
}

pub(crate) fn temporally_visible(fact: &FactRow, as_of_epoch: i64, include_archived: bool) -> bool {
    if !valid_time_contains(fact, as_of_epoch) {
        return false;
    }
    let historical_valid_archived = fact.staleness_tier == "archived"
        && fact.valid_until_epoch.is_some_and(|until| as_of_epoch < until);
    include_archived || fact.staleness_tier == "hot" || historical_valid_archived
}

/// Search durable facts without altering the frozen passage-retrieval
/// surface. Project containment is enforced first; support eligibility then
/// remains necessary for every returned fact, so revocation, supersession,
/// deletion, effective time and evidence scope withdraw memory fail-closed.
/// Owned, store-independent snapshot of every input the fact-search ranking
/// pipeline needs. Constructed under the store lock (SQL, eligibility,
/// lexical/BM25 recall and entity-name preload only); `rank` then performs
/// all neural inference — query embedding, cached projected visible-tag
/// embeddings and MiniLM reranking — with no store access at all, so the
/// server can run the expensive half outside `Mutex<Store>`.
pub struct FactSearchSnapshot {
    query: String,
    as_of: String,
    scope: String,
    facts: Vec<FactRow>,
    rows: Vec<OwnedVisibleRow>,
    admissible: HashSet<String>,
    scores: HashMap<String, f64>,
    entity_hit_ids: HashSet<String>,
    secondary_entity_hit_ids: HashSet<String>,
    names: HashMap<String, String>,
    alert_pairs: Vec<AlertPairCapture>,
    fact_bias: HashMap<String, f64>,
}

/// Owned projection of one belief-resolved visible row: index into
/// `snapshot.facts` plus the caller-visible tags, citations and assertion
/// time that belief resolution produced.
struct OwnedVisibleRow {
    fact_idx: usize,
    tags: Vec<String>,
    citations: Vec<String>,
    asserted_at: String,
    object_enrichment_withdrawn: bool,
}

pub fn search_facts(
    store: &Store,
    caller_projects: &[String],
    query: &str,
    as_of: &str,
    scope: &str,
    include_archived: bool,
    top_k: usize,
) -> Result<FactSearchResponse, StoreError> {
    fact_search_snapshot(store, caller_projects, query, as_of, scope, include_archived)?.rank(top_k)
}

/// Capture every SQL/lexical input fact ranking needs, under the caller's
/// store lock. No neural inference happens here.
pub fn fact_search_snapshot(
    store: &Store,
    caller_projects: &[String],
    query: &str,
    as_of: &str,
    scope: &str,
    include_archived: bool,
) -> Result<FactSearchSnapshot, StoreError> {
    if !crate::types::valid_calendar_date(as_of) {
        return Err(invalid_fact(format!("as_of must be YYYY-MM-DD, got {as_of:?}")));
    }
    let as_of_epoch = unix_seconds_from_iso(as_of)
        .ok_or_else(|| invalid_fact(format!("as_of must be valid ISO chronology, got {as_of:?}")))?;
    let eligible = crate::store::eligible_revisions(store, caller_projects, as_of, scope)?;
    let mut facts = load_all_facts(store)?;
    let query_terms = content_terms(query);
    let query_tokens = phrase_tokens(query);

    // Entity/alias recall. Exact contiguous token-phrase matching avoids both
    // substring false positives ("cat" in "concatenate") and any cross-project
    // alias leakage: entity rows outside caller projects are never loaded.
    let mut entity_hit_ids = HashSet::new();
    let mut secondary_entity_hit_ids = HashSet::new();
    if !caller_projects.is_empty() {
        let marks = caller_projects.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT entity_id, project, canonical_name, entity_kind FROM entities WHERE project IN ({marks})");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(caller_projects.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
        })?;
        let entities: Vec<(String, String, String, String)> = rows.collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut aliases: Vec<(String, String)> = Vec::new();
        let sql = format!("SELECT entity_id, alias_norm FROM entity_aliases WHERE project IN ({marks})");
        let mut stmt = store.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(caller_projects.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            aliases.push(row?);
        }
        drop(stmt);
        for (id, _project, name, _) in &entities {
            if phrase_contained(&query_tokens, &phrase_tokens(name)) {
                entity_hit_ids.insert(id.clone());
            }
        }
        for (id, alias) in aliases {
            if phrase_contained(&query_tokens, &phrase_tokens(&alias)) {
                entity_hit_ids.insert(id);
            }
        }

        // First-person conversational queries refer to the user profile when
        // no explicit person is named. Entity identity remains project-local;
        // this only adds ranking/precision evidence for caller-visible rows.
        let first_person = query_tokens.iter().any(|t| matches!(t.as_str(), "i"|"my"|"me"|"mine"|"we"|"our"));
        let explicit_person = entities.iter().any(|(id, _, _, kind)| entity_hit_ids.contains(id) && kind == "person" && !id.is_empty());
        if first_person && !explicit_person {
            for (id, _project, name, _) in &entities {
                if name.eq_ignore_ascii_case("user") {
                    entity_hit_ids.insert(id.clone());
                }
            }
        }

        // Project-local possessive and compound sub-entities are linked at a
        // lower score than the primary entity. The check is token/contiguous-
        // text based and never crosses caller-project boundaries.
        for (base_id, base_project, base_name, _) in &entities {
            if !entity_hit_ids.contains(base_id) {
                continue;
            }
            let base = base_name.to_ascii_lowercase();
            for (candidate_id, candidate_project, candidate_name, _) in &entities {
                if candidate_id == base_id || candidate_project != base_project || entity_hit_ids.contains(candidate_id) {
                    continue;
                }
                let candidate = candidate_name.to_ascii_lowercase();
                let possessive = candidate.starts_with(&format!("{base}'s "))
                    || candidate.starts_with(&format!("{base}s' "));
                let compound = candidate.starts_with(&format!("{base} and "))
                    || candidate.ends_with(&format!(" and {base}"));
                if possessive || compound {
                    secondary_entity_hit_ids.insert(candidate_id.clone());
                }
            }
        }
    }

    // Establish the valid belief state before lexical/dense recall. This first
    // pass intentionally ignores query relevance: if a scoped correction is
    // the dominant member of a slot, the older base belief must be suppressed
    // even when the correction itself does not match the query string. Valid
    // time and support eligibility are part of belief truth; display staleness
    // is applied later. In particular an archived correction is not deleted or
    // retracted, so it still prevents an older hot duplicate from resurrecting
    // an obsolete belief in a scoped read. Belief resolution is shared with
    // entity profiles through `resolve_visible_beliefs` so both read paths
    // can never disagree about what is currently true.
    let all_edges = super::edges::load_fact_edges(store)?;
    let assertion_readout = project_assertion_state(store, &mut facts, &eligible, as_of_epoch)?;
    let alert_pairs = evaluate_and_apply_edges(&mut facts, &eligible, as_of_epoch, &assertion_readout, scope, &all_edges)?;
    let belief_rows = resolve_visible_beliefs(store, &facts, &eligible, as_of_epoch, scope, &assertion_readout)?;

    // Display admissibility is narrower than belief-state admissibility: it
    // applies staleness and, for caller-home projects only, the project-local
    // entity constraint. Entity IDs and aliases are deliberately project-local,
    // so they are a precision constraint only where the caller owns that
    // identity namespace. They must never be a hard visibility constraint for
    // a foreign-project fact whose Tier-1 support was explicitly shared and is
    // already caller-visible; otherwise an unrelated same-name local entity
    // (or alias) can hide legitimate cross-project memory. Foreign-project
    // entity matches remain ranking evidence through normal fact text recall,
    // never an authorization decision.
    let constrain_to_mentioned_entities = !entity_hit_ids.is_empty();
    let query_content_terms: HashSet<String> = query.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| w.len() >= 3).map(str::to_string).collect();
    let mut admissible = HashSet::new();
    for row in &belief_rows {
        let fact = row.fact;
        if !temporally_visible(fact, as_of_epoch, include_archived) {
            continue;
        }
        if matches!(fact.status.as_str(), "needs_recheck" | "stale_dependency" | "retracted") && !include_archived {
            continue;
        }
        let caller_home_fact = caller_projects.iter().any(|project| project == &fact.project);
        let entity_matched = entity_hit_ids.contains(&fact.subject_entity_id)
            || fact.object_entity_id.as_ref().is_some_and(|id| entity_hit_ids.contains(id))
            || secondary_entity_hit_ids.contains(&fact.subject_entity_id)
            || fact.object_entity_id.as_ref().is_some_and(|id| secondary_entity_hit_ids.contains(id));
        // Entity identity remains a precision filter only when the fact text
        // itself has no lexical overlap with the query. The object-text rescue
        // keeps values such as "olive oil at Costco" discoverable even when no
        // object entity row exists; unrelated same-subject facts do not crowd
        // out the asked slot.
        let object_lc = fact.object_text.to_ascii_lowercase();
        let object_overlap = query_content_terms.iter().any(|t| object_lc.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == t));
        if constrain_to_mentioned_entities && caller_home_fact && !entity_matched && !object_overlap {
            continue;
        }
        admissible.insert(fact.fact_id.clone());
    }

    let mut scores: HashMap<String, f64> = HashMap::new();
    for fact in &facts {
        if !admissible.contains(&fact.fact_id) {
            continue;
        }
        if entity_hit_ids.contains(&fact.subject_entity_id)
            || fact.object_entity_id.as_ref().is_some_and(|id| entity_hit_ids.contains(id))
        {
            *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 100.0;
        } else if secondary_entity_hit_ids.contains(&fact.subject_entity_id)
            || fact.object_entity_id.as_ref().is_some_and(|id| secondary_entity_hit_ids.contains(id))
        {
            *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 50.0;
        }
        // Exact object-text mention is a deterministic precision feature. BM25
        // is intentionally an OR recall mechanism, so without this signal a
        // query naming one value can be crowded out by structurally identical
        // facts that merely share subject/predicate.
        if phrase_contained(&query_tokens, &phrase_tokens(&fact.object_text)) {
            *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 60.0;
        }
    }

    // Caller-visible tag recall. Tags are revision-scoped provenance rather
    // than invariant fact content, so they are scored here over the visible
    // projection produced by belief resolution — never baked into the durable
    // FTS row. A revoked contributing revision withdraws its tag from lexical
    // retrieval exactly as it withdraws it from display. Compound tags match
    // both as wholes and as stemmed parts, symmetric with stemmed query terms.
    if !query_terms.is_empty() {
        for row in &belief_rows {
            let fact = row.fact;
            if !admissible.contains(&fact.fact_id) || row.tags.is_empty() {
                continue;
            }
            let matched_tags = row
                .tags
                .iter()
                .filter(|tag| {
                    let mut tokens: Vec<&str> = tag.split('_').collect();
                    tokens.push(tag.as_str());
                    tokens.iter().any(|token| {
                        let stemmed = crate::search::stem_token(token);
                        query_terms.contains(&stemmed)
                    })
                })
                .count();
            if matched_tags > 0 {
                *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 20.0 + matched_tags as f64 * 4.0;
            }
        }
    }

    // BM25 recall over the derived fact index. There is deliberately no SQL
    // LIMIT here: ineligible rows are discarded first, then the first 64
    // admissible matches are scored. FTS failures are propagated fail-closed.
    if !query_terms.is_empty() {
        let q = fts_query(&query_terms);
        let mut stmt = store.conn.prepare(
            "SELECT fact_id, bm25(facts_fts) AS score FROM facts_fts WHERE facts_fts MATCH ?1 ORDER BY score ASC, fact_id ASC",
        )?;
        let rows = stmt.query_map(params![q], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        })?;
        let mut rank = 0usize;
        for row in rows {
            let (fact_id, bm) = row?;
            if !admissible.contains(&fact_id) {
                continue;
            }
            // A withdrawn object enrichment leaves the revoked entity name
            // baked into the durable FTS row: that stale hit must never
            // recall the fact. Withdrawn rows are scored lexically against
            // their caller-visible projected content below instead.
            if assertion_readout
                .facts
                .get(&fact_id)
                .is_some_and(|projection| projection.object_enrichment_withdrawn)
            {
                continue;
            }
            *scores.entry(fact_id).or_insert(0.0) +=
                20.0 + (64.0 - rank as f64) / 64.0 - bm.min(0.0) * 0.001;
            rank += 1;
            if rank == 64 {
                break;
            }
        }
    }

    // Preload every entity name the ranking half can need: subject/object
    // names of admissible rows feed the projected visible semantic texts, the
    // MiniLM rerank strings and the final hit construction, all off-lock.
    let mut ids_needed: Vec<String> = Vec::new();
    for row in &belief_rows {
        if !admissible.contains(&row.fact.fact_id) {
            continue;
        }
        ids_needed.push(row.fact.subject_entity_id.clone());
        ids_needed.extend(row.fact.object_entity_id.iter().cloned());
    }
    // Alert-pair subjects need display names too: a superseded premise is
    // typically NOT an admissible current fact, so without preloading here
    // the alert surface would emit the raw internal entity id instead of
    // the human subject name.
    ids_needed.extend(alert_pairs.iter().map(|pair| pair.subject.clone()));
    ids_needed.sort();
    ids_needed.dedup();
    let names = entity_names(store, &ids_needed)?;

    // Withdrawn-enrichment rows were excluded from stale facts_fts recall
    // above. Score them lexically against exactly their caller-visible
    // projected content — subject display name, predicate, object text,
    // projected object-entity display name, scope and visible aliases — so
    // the surviving literal fact stays discoverable through the evidence
    // that actually grounds it while the revoked entity name pulls nothing.
    if !query_terms.is_empty() {
        let withdrawn: Vec<&FactRow> = belief_rows
            .iter()
            .filter(|row| admissible.contains(&row.fact.fact_id))
            .map(|row| row.fact)
            .filter(|fact| {
                assertion_readout
                    .facts
                    .get(&fact.fact_id)
                    .is_some_and(|projection| projection.object_enrichment_withdrawn)
            })
            .collect();
        if !withdrawn.is_empty() {
            let mut ent_ids: Vec<String> = Vec::new();
            for fact in &withdrawn {
                ent_ids.push(fact.subject_entity_id.clone());
                ent_ids.extend(fact.object_entity_id.iter().cloned());
            }
            ent_ids.sort();
            ent_ids.dedup();
            let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
            for chunk in ent_ids.chunks(500) {
                let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!("SELECT entity_id, alias_norm FROM entity_aliases WHERE entity_id IN ({marks})");
                let mut stmt = store.conn.prepare(&sql)?;
                let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                for row in rows {
                    let (id, alias) = row?;
                    aliases.entry(id).or_default().push(alias);
                }
            }
            for fact in withdrawn {
                let mut content: Vec<String> = vec![
                    names.get(&fact.subject_entity_id).cloned().unwrap_or_default(),
                    fact.predicate.replace('_', " "),
                    fact.object_text.clone(),
                    fact.scope.clone(),
                ];
                if let Some(id) = fact.object_entity_id.as_deref() {
                    content.push(names.get(id).cloned().unwrap_or_default());
                }
                for id in std::iter::once(&fact.subject_entity_id).chain(fact.object_entity_id.iter()) {
                    content.extend(aliases.get(id).cloned().unwrap_or_default());
                }
                let stems: HashSet<String> = content
                    .iter()
                    .flat_map(|piece| phrase_tokens(piece))
                    .map(|token| crate::search::stem_token(&token))
                    .collect();
                let matched = query_terms.iter().filter(|term| stems.contains(*term)).count();
                if matched > 0 {
                    *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 20.0 + matched as f64 * 2.0;
                }
            }
        }
    }

    let index_of: HashMap<String, usize> = facts
        .iter()
        .enumerate()
        .map(|(i, f)| (f.fact_id.clone(), i))
        .collect();
    let rows = belief_rows
        .iter()
        .map(|row| OwnedVisibleRow {
            fact_idx: index_of[&row.fact.fact_id],
            tags: row.tags.clone(),
            citations: row.citations.clone(),
            asserted_at: row.asserted_at.clone(),
            object_enrichment_withdrawn: assertion_readout
                .facts
                .get(&row.fact.fact_id)
                .is_some_and(|projection| projection.object_enrichment_withdrawn),
        })
        .collect();
    let fact_bias = super::feedback::fact_biases(store, caller_projects, scope)?;
    Ok(FactSearchSnapshot {
        query: query.to_string(),
        as_of: as_of.to_string(),
        scope: scope.to_string(),
        facts,
        rows,
        admissible,
        scores,
        entity_hit_ids,
        secondary_entity_hit_ids,
        names,
        alert_pairs,
        fact_bias,
    })
}

impl FactSearchSnapshot {
    /// Neural ranking half: query embedding, cached projected visible-tag
    /// dense embeddings and MiniLM reranking. Performs no store access, so it
    /// is safe to run outside the store mutex (or off the async executor
    /// entirely).
    pub fn rank(mut self, top_k: usize) -> Result<FactSearchResponse, StoreError> {
    let query = self.query.as_str();
    let facts = &self.facts;
    let admissible = &self.admissible;
    let entity_hit_ids = &self.entity_hit_ids;
    let secondary_entity_hit_ids = &self.secondary_entity_hit_ids;
    let scope = self.scope.as_str();
    let mut scores = std::mem::take(&mut self.scores);

    // Optional dense recall. Cosine contributes ranking evidence, never
    // visibility. The dense shortlist is likewise drawn only after the support
    // eligibility filter, so private dense neighbors cannot crowd out visible
    // facts before take(24).
    let facts_embed_timer = crate::profiling::timer(crate::profiling::Stage::FactsEmbed);
    let facts_qv = crate::embed::embed_query(query);
    drop(facts_embed_timer);
    let fact_plan = crate::search::plan::plan_query_with_embedding(query, top_k, facts_qv.as_deref());
    let mut dense = Vec::new();
    if let Some(qv) = facts_qv.as_deref() {
        // The durable embedding is computed over the durable union of tags.
        // It is reusable verbatim only when the caller-visible projection is
        // that same union — the overwhelmingly common case. When a revoked or
        // hidden revision withdraws a contributed tag, the stored vector would
        // leak the withdrawn tag into dense retrieval, so the caller-visible
        // semantic text is embedded on the fly instead. Unavailable inference
        // simply contributes no dense evidence for those rows.
        let mut needs_visible_vector: Vec<(&FactRow, Vec<String>)> = Vec::new();
        for row in &self.rows {
            let fact = &facts[row.fact_idx];
            if !admissible.contains(&fact.fact_id) || fact.staleness_tier != "hot" {
                continue;
            }
            // The durable union embedding is reusable only when the visible
            // projection IS the durable union — same tags AND same object
            // enrichment. A withdrawn enrichment (revoked object-entity
            // assertion) leaves the revoked entity's name baked into the
            // stored vector, so the row embeds its projected text instead.
            if row.tags == fact.tags && !row.object_enrichment_withdrawn {
                if let Some(blob) = fact.embedding.as_deref() {
                    let sim = crate::embed::dot_le_bytes(qv, blob);
                    if sim > DENSE_RECALL_MIN_SIM {
                        dense.push((fact.fact_id.clone(), sim));
                    }
                }
            } else {
                needs_visible_vector.push((fact, row.tags.clone()));
            }
        }
        if !needs_visible_vector.is_empty() {
            let names = &self.names;
            let texts: Vec<String> = needs_visible_vector
                .iter()
                .map(|(fact, tags)| {
                    let subject = names.get(&fact.subject_entity_id).cloned().unwrap_or_default();
                    let object_entity = fact
                        .object_entity_id
                        .as_deref()
                        .and_then(|id| names.get(id))
                        .cloned()
                        .unwrap_or_default();
                    super::write::canonical_fact_semantic_text(&subject, &fact.predicate, &fact.object_text, &object_entity, tags)
                })
                .collect();
            if let Some(vectors) = super::write::cached_projected_fact_embeddings(&texts) {
                if vectors.len() == needs_visible_vector.len() {
                    for ((fact, _), vector) in needs_visible_vector.iter().zip(vectors.iter()) {
                        let sim = crate::embed::dot(qv, vector);
                        if sim > DENSE_RECALL_MIN_SIM {
                            dense.push((fact.fact_id.clone(), sim));
                        }
                    }
                }
            }
        }
        dense.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        for (rank, (fact_id, sim)) in dense.iter().take(24).enumerate() {
            *scores.entry(fact_id.clone()).or_insert(0.0) += *sim as f64 * 18.0 + (24.0 - rank as f64) / 6.0;
        }
    }

    // Intent-conditioned routing is a soft ordering signal only. It runs after
    // visibility/belief-state admissibility has been fixed and before the
    // top-20 neural shortlist, so it can diversify which visible facts reach
    // MiniLM but can never resurrect hidden, stale, unsupported or superseded
    // rows. The constants are deliberately modest relative to entity (+100),
    // exact-object (+60), lexical (roughly +20) and CE (20x) evidence.
    if fact_plan.intent == crate::search::plan::QueryIntent::PreferenceInference && !entity_hit_ids.is_empty() {
        for fact in facts.iter().filter(|f| admissible.contains(&f.fact_id)) {
            let entity_matched = entity_hit_ids.contains(&fact.subject_entity_id)
                || fact.object_entity_id.as_ref().is_some_and(|id| entity_hit_ids.contains(id))
                || secondary_entity_hit_ids.contains(&fact.subject_entity_id)
                || fact.object_entity_id.as_ref().is_some_and(|id| secondary_entity_hit_ids.contains(id));
            if entity_matched && preference_profile_fact(fact) {
                *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 4.0;
            }
        }
    }
    if fact_plan.intent == crate::search::plan::QueryIntent::CurrentState {
        for fact in facts.iter().filter(|f| admissible.contains(&f.fact_id)) {
            if fact.status == "active" && fact.slot_cardinality == "single" {
                *scores.entry(fact.fact_id.clone()).or_insert(0.0) += 4.0;
            }
        }
    }

    let mut visible = Vec::new();
    #[derive(Default)]
    struct Slot {
        first: Option<String>,
        distinct: bool,
        recalled: bool,
    }
    // Evaluate every eligible mate, including archived and non-recalled
    // contradictions, before the display or neural shortlist is truncated.
    let mut slots = HashMap::<(&str, &str, &str), Slot>::new();
    for row in &self.rows {
        let fact = &facts[row.fact_idx];
        let score = scores.get(&fact.fact_id);
        if let Some(score) = score {
            visible.push((fact, *score, row));
        }
        if fact.slot_cardinality != "single" || !matches!(fact.status.as_str(), "active" | "conflicted") {
            continue;
        }
        let key = if scope.is_empty() {
            (fact.project.as_str(), fact.claim_slot.as_str(), "")
        } else {
            (fact.project.as_str(), fact.subject_entity_id.as_str(), fact.predicate.as_str())
        };
        let slot = slots.entry(key).or_default();
        let identity = object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text);
        slot.recalled |= score.is_some();
        if let Some(first) = &slot.first {
            slot.distinct |= first != &identity;
        } else {
            slot.first = Some(identity);
        }
    }
    let conflict = slots.values().any(|slot| slot.recalled && slot.distinct)
        || visible.iter().any(|(fact, _, _)| fact.status == "conflicted");

    let mut ranked_len = visible.len();
    if crate::rerank::available() && !visible.is_empty() {
        // Choose the top scored candidates before neural reranking. The row
        // order at this point is fact_id order, not relevance order.
        visible.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then(b.0.valid_from_epoch.cmp(&a.0.valid_from_epoch))
                .then(a.0.fact_id.cmp(&b.0.fact_id))
        });
        let top_n = visible.len().min(20);
        // Keep 14 combined-score leaders and fill six slots with the best
        // remaining dense matches. Backfill from combined order if needed.
        let mut next = 14;
        for (id, _) in dense.iter().take(24) {
            if next >= top_n { break; }
            if let Some(pos) = visible[next..].iter().position(|v| &v.0.fact_id == id) {
                visible[next..=next + pos].rotate_right(1);
                next += 1;
            }
        }
        let names = &self.names;
        let ranked: Vec<(usize, String)> = visible
            .iter()
            .take(top_n)
            .enumerate()
            .map(|(i, (fact, _, row))| {
                let subject_name = names.get(&fact.subject_entity_id).cloned().unwrap_or_else(|| fact.subject_entity_id.clone());
                let text = format!("{} {} {} [{}] ({})", subject_name, fact.predicate.replace('_', " "), fact.object_text, row.tags.join(" "), fact.valid_from);
                (i, text)
            })
            .collect();
        let passages: Vec<String> = ranked.iter().map(|(_, t)| t.clone()).collect();
        crate::profiling::record_facts_rerank_candidates(passages.len());
        let facts_rerank_timer = crate::profiling::timer(crate::profiling::Stage::FactsRerank);
        let scores_ce_opt = crate::rerank::score_batch_facts(query, &passages);
        drop(facts_rerank_timer);
        if let Some(scores_ce) = scores_ce_opt.filter(|scores| scores.len() == top_n) {
            // MiniLM logits can be negative. Unscored candidates are only
            // backfill; an implicit zero logit must not beat the shortlist.
            ranked_len = top_n;
            for ((i, _), ce) in ranked.iter().zip(scores_ce.iter()) {
                if let Some(row) = visible.get_mut(*i) {
                    row.1 += (*ce as f64) * 20.0;
                }
            }
        }
    }

    // Ranking feedback is a strictly bounded tie-breaker: it shifts the final
    // ordering score by at most +/-4.5 among facts that belief resolution
    // already admitted. It can never resurrect a revoked, hidden, superseded
    // or ungrounded row (admissibility was fixed before scoring), never hide
    // a conflict (conflict detection ran on pre-feedback rows) and never
    // alter the truth content of a hit.
    for (fact, score, _) in visible.iter_mut() {
        if let Some(bias) = self.fact_bias.get(&fact.fact_id) {
            *score += bias;
        }
    }

    visible[..ranked_len].sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then(b.0.valid_from_epoch.cmp(&a.0.valid_from_epoch))
            .then(a.0.fact_id.cmp(&b.0.fact_id))
    });

    let limit = top_k.clamp(1, 50);
    visible.truncate(limit);
    let names = &self.names;

    let hits: Vec<FactHit> = visible
        .into_iter()
        .map(|(fact, _, row)| FactHit {
            subject: names.get(&fact.subject_entity_id).cloned().unwrap_or_default(),
            predicate: fact.predicate.clone(),
            object: fact.object_text.clone(),
            slot_cardinality: fact.slot_cardinality.clone(),
            valid_from: fact.valid_from.clone(),
            asserted_at: row.asserted_at.clone(),
            valid_until: fact.valid_until.clone(),
            status: fact.status.clone(),
            staleness_tier: fact.staleness_tier.clone(),
            scope: fact.scope.clone(),
            claim_slot: fact.claim_slot.clone(),
            tags: row.tags.clone(),
            fact_id: fact.fact_id.clone(),
            citations: row.citations.clone(),
        })
        .collect();
    let status = if conflict {
        "conflicting_evidence"
    } else if hits.is_empty() {
        "insufficient_context"
    } else {
        "ok"
    };

    // Zero-LLM stale-premise interception. An alert fires only when the query
    // explicitly references the outdated premise: either the exact object
    // text, or every distinguishing content term of the superseded object
    // that does not appear in the current replacement. Querying about the
    // current value alone therefore never emits a spurious alert, and pairs
    // were captured strictly from caller-eligible citation-backed facts.
    let query_tokens = phrase_tokens(query);
    // Subject scoping: when the query names any caller-visible entity, the
    // premise it references is THAT subject's belief — superseded rows of
    // other subjects are noise and must not alert. Subject-free premise
    // queries ("who still lives in Paris?") hit no entity and retain
    // object-only matching across all subjects.
    let subject_scoped = !self.entity_hit_ids.is_empty() || !self.secondary_entity_hit_ids.is_empty();
    let mut alerts = Vec::new();
    for pair in &self.alert_pairs {
        if subject_scoped
            && !self.entity_hit_ids.contains(&pair.subject)
            && !self.secondary_entity_hit_ids.contains(&pair.subject)
        {
            continue;
        }
        let old_tokens = phrase_tokens(&pair.superseded_object);
        if old_tokens.is_empty() {
            continue;
        }
        let exact = phrase_contained(&query_tokens, &old_tokens);
        // Stemmed comparison on both sides: a term only counts as
        // distinguishing when its stem is absent from the replacement, and a
        // natural query inflection ("allow" for "allows") still matches.
        let stemmed = |tokens: &[String]| -> HashSet<String> {
            tokens.iter().map(|t| crate::search::tokenize::stem_token(t)).collect()
        };
        let new_stems = stemmed(&phrase_tokens(&pair.current_object));
        let query_stems = stemmed(&query_tokens);
        let distinguishing: Vec<String> = old_tokens
            .iter()
            .filter(|token| token.len() >= 3 && !new_stems.contains(&crate::search::tokenize::stem_token(token)))
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let strong = !distinguishing.is_empty()
            && distinguishing.iter().all(|token| query_stems.contains(&crate::search::tokenize::stem_token(token)));
        if exact || strong {
            alerts.push(super::StalePremiseAlert {
                superseded_fact_id: pair.superseded_fact_id.clone(),
                subject: self.names.get(&pair.subject).cloned().unwrap_or_else(|| pair.subject.clone()),
                predicate: pair.predicate.clone(),
                superseded_object: pair.superseded_object.clone(),
                superseded_valid_from: pair.superseded_valid_from.clone(),
                superseded_valid_until: pair.superseded_valid_until.clone(),
                superseded_citations: pair.superseded_citations.clone(),
                current_fact_id: pair.current_fact_id.clone(),
                current_object: pair.current_object.clone(),
                current_valid_from: pair.current_valid_from.clone(),
                current_citations: pair.current_citations.clone(),
                reason: pair.reason.clone(),
            });
        }
    }

    Ok(FactSearchResponse {
        status: status.to_string(),
        query: query.to_string(),
        facts: hits,
        effective_time: self.as_of.clone(),
        stale_premise_alerts: alerts,
    })
    }
}
