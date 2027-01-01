//! L4 bridge resolution and candidate hydration. Every fact/edge/entity
//! read flows through `facts::graph_read` — the single effective-truth
//! owner — so scope dominance, historical valid-time projection,
//! retractions, edge-revision eligibility and complete conjunctive support
//! groups hold exactly as M3.6-C specifies. Passage hydration batches its
//! SQL and re-validates revision eligibility per row: nothing restricted,
//! revoked, superseded, future-dated or foreign can ever enter the pool.

use std::collections::{HashMap, HashSet};

use crate::facts::graph_read::{self, BridgeRead};
use crate::search::{query_terms, salient_entities, stemmed_tokens, CandidateRow, CorpusView};
use crate::store::{eligible_revisions, RevisionMeta, Store, StoreError};

/// Batch-hydrate passages into a view's candidate pool (K3): one batch
/// revision lookup, strict per-row eligibility, exact `claim_key` /
/// `authority` propagation from the eligibility metadata — never `""`/`0` —
/// and genuine SQL errors propagated rather than swallowed.
pub(crate) fn append_candidates(
    store: &Store,
    view: &mut CorpusView,
    pids: Vec<String>,
    eligible: &HashMap<String, RevisionMeta>,
) -> Result<(), StoreError> {
    let present: HashSet<String> = view.candidates.iter().map(|c| c.passage_id.clone()).collect();
    let todo: Vec<String> = pids.into_iter().filter(|p| !present.contains(p)).collect();
    if todo.is_empty() {
        return Ok(());
    }
    // One batch revision lookup — zero per-passage SQL loops.
    let revision_of: HashMap<String, String> = {
        let marks = todo.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT id, revision FROM passages WHERE id IN ({marks})");
        let mut stmt = store.conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = todo.iter().map(|p| p as &dyn rusqlite::types::ToSql).collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (pid, rev) = row?;
            map.insert(pid, rev);
        }
        map
    };
    // Defense in depth: any passage whose revision is not caller-eligible
    // is skipped before hydration — restricted evidence can never pool.
    let todo: Vec<String> = todo
        .into_iter()
        .filter(|pid| revision_of.get(pid).is_some_and(|rev| eligible.contains_key(rev)))
        .collect();
    if todo.is_empty() {
        return Ok(());
    }
    let revs: Vec<String> = todo.iter().filter_map(|pid| revision_of.get(pid).cloned()).collect();
    let chain = crate::store::chain_ancestors_for(store, revs.iter().map(String::as_str))?;
    for pid in todo {
        if view.candidates.iter().any(|c| c.passage_id == pid) {
            continue;
        }
        let cols = "f.index_text, p.revision, p.section, p.text, r.article_id, s.title,
                        COALESCE(r.occurred_at,''), r.source_type, r.author,
                        COALESCE(r.scope,''), COALESCE(r.effective_from,''), COALESCE(r.effective_until,'')";
        type Row = (String, String, String, String, String, String, String, String, String, String, String, String);
        let read_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Row> {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?, row.get(10)?, row.get(11)?))
        };
        let fast = format!(
            "SELECT {cols}
                 FROM passages p
                 JOIN revisions r ON p.revision = r.revision
                 JOIN sources s ON r.article_id = s.article_id
                 JOIN passage_fts_map m ON m.passage_id = p.id
                 JOIN passages_fts f ON f.rowid = m.fts_rowid
                 WHERE p.id = ?1 AND f.passage_id = p.id"
        );
        let row: Row = match store.conn.query_row(&fast, rusqlite::params![pid], read_row) {
            Ok(row) => row,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                let fallback = format!(
                    "SELECT {cols}
                         FROM passages p
                         JOIN revisions r ON p.revision = r.revision
                         JOIN sources s ON r.article_id = s.article_id
                         JOIN passages_fts f ON f.passage_id = p.id
                         WHERE p.id = ?1"
                );
                match store.conn.query_row(&fallback, rusqlite::params![pid], read_row) {
                    Ok(row) => row,
                    Err(rusqlite::Error::QueryReturnedNoRows) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        };
        let (index_text, revision, section, text, article_id, title, occurred, stype, author, scope, eff_from, eff_until) = row;
        let ancestors = chain.get(&revision).cloned().unwrap_or_default();
        let (claim_key, authority) = eligible
            .get(&revision)
            .map(|m| (m.claim_key.clone(), m.authority))
            .unwrap_or_default();
        let captured_pid = view.funnel.as_ref().map(|_| pid.clone());
        view.candidates.push(CandidateRow {
            passage_id: pid,
            score: 0.0,
            index_text,
            article_id,
            revision,
            section,
            text,
            title,
            dense_rank: None,
            occurred_at: occurred,
            source_type: stype,
            author,
            claim_key,
            authority,
            ancestors,
            lexically_matched: false,
            bm_rank: usize::MAX,
            scope,
            effective_from: eff_from,
            effective_until: eff_until,
        });
        if let (Some(f), Some(pid)) = (view.funnel.as_mut(), captured_pid) {
            f.pool_ids.push(pid);
        }
    }
    Ok(())
}

/// Construct a genuine `CorpusView` directly from targeted passages (K7):
/// when the lexical scan found nothing but effective entity facts ground
/// real evidence, L1 must evaluate THAT evidence — never an empty pool.
/// Corpus statistics replicate the exact caller-eligible access boundary
/// of `CorpusView::fetch_with_temporal`: eligible-only `df`, `npass` and
/// source inventory.
pub(crate) fn build_corpus_view_from_passages(
    store: &Store,
    terms: &[String],
    targeted: Vec<String>,
    eligible: &HashMap<String, RevisionMeta>,
    plan: crate::search::plan::QueryPlan,
    capture_funnel: bool,
) -> Result<CorpusView, StoreError> {
    let mut funnel = capture_funnel.then(crate::search::RetrievalFunnel::default);
    if let Some(f) = funnel.as_mut() {
        f.eligible_revisions = eligible.len();
        f.eligible_passages = crate::search::recall::eligible_passage_count(store, eligible)?;
    }
    let mut view = CorpusView {
        candidates: Vec::new(),
        sources: Vec::new(),
        df: HashMap::new(),
        npass: 0,
        plan,
        funnel,
    };
    append_candidates(store, &mut view, targeted, eligible)?;
    if view.candidates.is_empty() {
        return Ok(view);
    }
    // Source inventory keyed on eligibility, exactly like fetch.
    let eligible_articles: HashSet<String> = eligible.values().map(|m| m.article_id.clone()).collect();
    {
        let mut stmt = store.conn.prepare("SELECT article_id, title FROM sources")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        for row in rows {
            let row = row?;
            if eligible_articles.contains(&row.0) {
                view.sources.push(row);
            }
        }
    }
    // Caller-eligible passage count.
    {
        let counts = store.passage_counts();
        if let Some(c) = counts.as_ref() {
            view.npass = eligible.keys().map(|rev| c.counts.get(rev).copied().unwrap_or(0)).sum();
        }
    }
    // Caller-eligible document frequencies for the query terms — identical
    // inverted-index computation to fetch_with_temporal.
    let unique_terms: std::collections::BTreeSet<&String> = terms.iter().collect();
    for term in unique_terms {
        let mut count = 0usize;
        let pattern = format!("\"{}\"", term.replace('"', ""));
        if term.is_ascii() {
            let mut stmt = store.conn.prepare(
                "SELECT f.passage_id, p.revision FROM passages_fts f JOIN passages p ON f.passage_id = p.id WHERE passages_fts MATCH ?1"
            )?;
            let rows = stmt.query_map(rusqlite::params![pattern], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut seen = HashSet::new();
            for row in rows {
                let row = row?;
                if eligible.contains_key(&row.1) && seen.insert(row.0) {
                    count += 1;
                }
            }
        } else {
            let mut stmt = store.conn.prepare(
                "SELECT f.passage_id, f.index_text, p.revision FROM passages_fts f JOIN passages p ON f.passage_id = p.id WHERE passages_fts MATCH ?1"
            )?;
            let rows = stmt.query_map(rusqlite::params![pattern], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })?;
            let mut seen = HashSet::new();
            for row in rows {
                let row = row?;
                if eligible.contains_key(&row.2) && row.1.split_whitespace().any(|tok| tok == term) && seen.insert(row.0) {
                    count += 1;
                }
            }
        }
        view.df.insert(term.clone(), count);
    }
    Ok(view)
}

/// Batched passage→revision lookup (M4): one `WHERE id IN (...)` query per
/// chunk instead of a per-passage SQL loop — the same bounded batching the
/// rest of the module already uses for hydration.
fn batch_revisions(store: &Store, pids: &[String]) -> Result<std::collections::HashMap<String, String>, StoreError> {
    let mut out = std::collections::HashMap::new();
    for chunk in pids.chunks(300) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT id, revision FROM passages WHERE id IN ({marks})");
        // Constant SQL over the fixed schema — a prepare or execution
        // failure here is genuine storage corruption, never caller shape:
        // propagate it rather than silently degrading bridge priority.
        let mut stmt = store.conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = chunk.iter().map(|p| p as &dyn rusqlite::types::ToSql).collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let row = row?;
            out.insert(row.0, row.1);
        }
    }
    Ok(out)
}

/// One discovered L4 bridge candidate with full provenance: which primary
/// query seed entity its truth-resolved chain descends from (None for
/// Bridge B lexical/co-occurrence fallbacks and unattributed pivot seeds),
/// the chain depth the evidence sits at, and whether the chain is a
/// structured M3.6-C truth-resolved Bridge A chain rooted in a primary
/// query seed — the exact metadata entity-balanced admission, wide-cascade
/// clamp interaction and entity-balanced selection downstream require.
#[derive(Debug, Clone)]
pub(crate) struct BridgeCandidate {
    pub passage_id: String,
    /// Primary query seed entity this truth-resolved chain originates from.
    pub seed_entity_id: Option<String>,
    /// 1/2/3 for structured Bridge A chain evidence; 0 for Bridge B.
    pub hop_depth: u8,
    pub priority: i64,
    /// True ONLY for M3.6-C truth-resolved Bridge A chains rooted in a
    /// primary query seed entity — never for pivots or lexical fallbacks.
    pub structured_query_seed: bool,
    /// True when the emitting fact itself is CONFLICTED: the passage is
    /// evidence of one branch of an unresolved contradiction. Selection
    /// uses this to surface BOTH branches of a conflict instead of silently
    /// settling on whichever branch the cross-encoder happens to prefer.
    pub conflicted: bool,
}

/// Bounded 2/3-hop truth-verified traversal over the effective bridge graph:
///
/// - Hop 1 resolves the effective graph of the primary query seeds (plus the
///   bounded, separately-attributed `l3_top` pivot seeds). Every surviving
///   fact's support passages become depth-1 candidates attributed to the
///   primary seed whose slot they touch; ACTIVE facts with an object entity
///   extend the frontier for the next hop.
/// - A CONFLICTED hop fact still surfaces its own supporting passages as
///   conflict evidence — but its object entity NEVER enters the frontier:
///   traversal never silently certifies a downstream hop through an
///   unresolved contradiction.
/// - Hop 2 re-resolves the graph of the bounded hop-1 intermediates; hop 3
///   runs ONLY when hop 2 yielded active entity links to further targets and
///   is strictly capped in total slots, so latency and work stay bounded.
/// - Every hop flows through `graph_read::effective_bridge_graph` — the
///   single effective-truth owner — so scope dominance, valid-time
///   projection at `as_of`, revocation, corrects/contradicts and complete
///   conjunctive support groups hold exactly; a revoked, foreign, wrong-
///   scope, future-dated or broken-support fact can never extend a chain.
///
/// Cycle safety: an entity enters the frontier exactly once; re-visiting
/// entities are skipped, so cyclic memberships terminate in bounded work.
#[allow(clippy::too_many_arguments)]
fn structured_traversal(
    store: &Store,
    primary_seeds: &[String],
    pivot_seeds: &[String],
    uncovered: &[String],
    projects: &[String],
    as_of: &str,
    query_scope: &str,
    top3_set: &HashSet<&str>,
    top3_rev_set: &HashSet<String>,
    visible_entities: &mut HashSet<String>,
) -> Result<Vec<BridgeCandidate>, StoreError> {
    // entity -> origin primary seed (None for unattributed pivots). Pivot
    // seeds carry no primary attribution by construction — an unrelated
    // distractor sitting in l3_top can never masquerade as query-seed
    // evidence.
    let mut attribution: HashMap<String, Option<String>> = HashMap::new();
    let mut frontier: Vec<String> = Vec::new();
    for s in primary_seeds {
        attribution.insert(s.clone(), Some(s.clone()));
        frontier.push(s.clone());
    }
    for s in pivot_seeds {
        if !attribution.contains_key(s) {
            attribution.insert(s.clone(), None);
            frontier.push(s.clone());
        }
    }
    let as_of_epoch = crate::facts::unix_seconds_from_iso(as_of).unwrap_or(0);
    let mut out: Vec<BridgeCandidate> = Vec::new();
    let mut conflicted_objects: HashSet<String> = HashSet::new();
    // Total slot bound across every hop — hard ceiling on resolution work.
    let mut total_slots = 0usize;
    const TOTAL_SLOT_CAP: usize = 220;
    for depth in 1..=3u8 {
        if frontier.is_empty() || total_slots >= TOTAL_SLOT_CAP {
            break;
        }
        // Hop-3 expansion is strictly capped: fewer parallel intermediates
        // resolve at depth three than at depth two.
        let frontier_cap = match depth {
            1 => 16usize,
            2 => 16,
            _ => 8,
        };
        frontier.truncate(frontier_cap);
        // Emission attribution uses the start-of-depth snapshot: frontier
        // extension upgrades apply to the NEXT hop, so a pivot entity whose
        // attribution upgrades mid-loop never mislabels hop-2 evidence as
        // hop-1 within the same pass.
        let emission_attribution = attribution.clone();
        let read = BridgeRead { seeds: &frontier, uncovered_terms: uncovered, projects, as_of, scope: query_scope };
        let effective = graph_read::effective_bridge_graph(store, &read)?;
        total_slots += effective.len();
        // Visible-graph witness: every entity a resolved effective fact
        // touches is genuinely present in the caller's visible world. The
        // reverse is the oracle-critical direction — an entity whose ONLY
        // facts are retracted, foreign, future-dated, wrong-scope or
        // broken-support never appears here, because the truth pipeline
        // never surfaces those facts. The driver's seed-mention witness
        // filters by exactly this set, so acceptance and selection behavior
        // can never distinguish "retracted" from "never existed" through
        // the entity-resolution residue.
        for fact in &effective {
            visible_entities.insert(fact.subject_entity_id.clone());
            if let Some(obj) = fact.object_entity_id.as_ref() {
                visible_entities.insert(obj.clone());
            }
        }
        // Per-origin frontier bound: one high-degree intermediate can never
        // starve a sibling seed's expansion of hop budget.
        let mut per_origin: HashMap<Option<String>, usize> = HashMap::new();
        let mut next_frontier: Vec<String> = Vec::new();
        let all_fpids: Vec<String> = {
            let mut v: Vec<String> = Vec::new();
            for f in &effective {
                for pid in &f.passage_ids {
                    if !v.contains(pid) {
                        v.push(pid.clone());
                    }
                }
            }
            v
        };
        let revmap = batch_revisions(store, &all_fpids)?;
        let seed_set: HashSet<&str> = frontier.iter().map(String::as_str).collect();
        // Conflict taint: the object entity of a CONFLICTED fact touching
        // the frontier is a link the truth pipeline refused to certify. Its
        // downstream evidence must never re-enter through the pivot backdoor
        // unattributed — an attributed chain (which only ever extends
        // through ACTIVE links) stays admissible.
        for fact in &effective {
            if fact.status == "conflicted" {
                if let Some(obj) = fact.object_entity_id.as_ref() {
                    conflicted_objects.insert(obj.clone());
                }
            }
        }
        for fact in &effective {
            // Candidate emission covers every fact the truth pipeline
            // resolved for this frontier — three shapes:
            //   1. subject-anchored: the fact is OWNED BY a frontier entity
            //      (chains extend through these — see below);
            //   2. reverse-touching: the fact's OBJECT entity is a frontier
            //      entity — evidence about the seed from another subject's
            //      perspective, attributed to the seed it touches but never
            //      extending the chain;
            //   3. edge-closure: pulled into resolution by a depends_on /
            //      corrects closure rather than entity ownership (e.g. the
            //      premise fact of a seed's dependent claim) — legitimate
            //      truth-verified bridge evidence, emitted unattributed.
            let (mut origin, subject_anchored) = if let Some(o) = emission_attribution.get(&fact.subject_entity_id).cloned() {
                (o, true)
            } else if let Some(obj) = fact.object_entity_id.as_ref().and_then(|o| emission_attribution.get(o)).cloned() {
                (obj, false)
            } else {
                (None, false)
            };
            // Cross-chain contamination guard: reverse-touching emission
            // (the fact's OBJECT is a frontier entity) is legitimately
            // seed-centric evidence at depth 1 — facts about the query
            // entity from another subject's perspective. At depth >= 2 the
            // frontier entity is itself a chain intermediate reached as the
            // object of an upstream fact, and inverse fan-in through it is
            // structurally different: a shared terminal object (the prize
            // every independent chain competes for, the city every ensemble
            // performs in) reverse-emits EVERY sibling chain's terminal
            // fact, falsely attributed to this seed at the deepest hop —
            // where depth-tiered balancing then prefers the noise over the
            // seed's own terminal. Chains extend forward through subject
            // ownership only, so reverse evidence at depth >= 2 emits
            // unattributed: still discoverable, never bucketed as the
            // seed's chain evidence.
            if !subject_anchored && depth >= 2 {
                origin = None;
            }
            let object_lower = fact.object_text.to_ascii_lowercase();
            let carries_uncovered = uncovered.iter().any(|t| object_lower.contains(t.as_str()));
            let connects_two = seed_set.contains(fact.subject_entity_id.as_str())
                && fact.object_entity_id.as_deref().is_some_and(|o| seed_set.contains(o) && o != fact.subject_entity_id);
            for pid in &fact.passage_ids {
                if top3_set.contains(pid.as_str()) {
                    continue;
                }
                if origin.is_none() && conflicted_objects.contains(&fact.subject_entity_id) {
                    continue;
                }
                if let Some(pos) = out.iter().position(|c| c.passage_id == *pid) {
                    // Attribution upgrade: a pivot seed can resolve a terminal
                    // fact at depth 1 BEFORE the primary query seed's chain
                    // reaches it at depth 2 — the unattributed emission must
                    // never permanently mask the truth-verified primary-seed
                    // attribution the entity balancing downstream keys on.
                    if out[pos].seed_entity_id.is_none() && origin.is_some() {
                        out[pos].seed_entity_id = origin.clone();
                        out[pos].hop_depth = depth;
                        out[pos].structured_query_seed = true;
                    }
                    continue;
                }
                let rev = revmap.get(pid).cloned().unwrap_or_default();
                let mut prio = 0i64;
                if connects_two {
                    prio += 2;
                }
                if carries_uncovered {
                    prio += 1;
                }
                if !rev.is_empty() && !top3_rev_set.contains(&rev) {
                    prio += 1;
                }
                out.push(BridgeCandidate {
                    passage_id: pid.clone(),
                    seed_entity_id: origin.clone(),
                    hop_depth: depth,
                    priority: prio,
                    structured_query_seed: origin.is_some(),
                    conflicted: fact.status == "conflicted",
                });
            }
            // Frontier extension: ONLY pointwise-active, non-conflicted
            // facts with an object entity. A conflicted intermediate link
            // surfaces its own evidence above but never certifies a
            // downstream hop. Pointwise-active means active NOW, or
            // superseded only AFTER this query's as_of — a historical read
            // at 2024 must traverse the membership that was true in 2024
            // even when a 2026 fact supersedes it; the truth pipeline
            // already projects exactly this window into the emitted
            // candidate set (see resolve_effective_facts), so refusing to
            // extend through it strands every historical chain at hop 1.
            let pointwise_active = fact.status == "active"
                || (fact.status == "superseded" && fact.valid_until_epoch.is_some_and(|u| as_of_epoch < u));
            if depth < 3 && subject_anchored && pointwise_active {
                if let Some(obj) = fact.object_entity_id.as_ref() {
                    // Pivot contamination must never starve a primary query
                    // seed's chain: an entity the pivots reached first (None
                    // attribution) still re-expands when a primary chain
                    // arrives, upgrading its attribution — the depth loop is
                    // hard-capped at 3, so re-expansion stays bounded.
                    let expand = match attribution.get(obj) {
                        None => true,
                        Some(None) => origin.is_some(),
                        Some(Some(_)) => false,
                    };
                    if expand && !next_frontier.contains(obj) {
                        let count = per_origin.entry(origin.clone()).or_insert(0);
                        if *count < 6 && next_frontier.len() < 16 {
                            *count += 1;
                            if origin.is_some() {
                                attribution.insert(obj.clone(), origin.clone());
                            } else {
                                attribution.entry(obj.clone()).or_insert(None);
                            }
                            next_frontier.push(obj.clone());
                        }
                    }
                }
            }
        }
        frontier = next_frontier;
    }
    Ok(out)
}

/// Bridge A (structured entity/fact/edge expansion through
/// `facts::graph_read`) + Bridge B (uncovered-facet salient-entity
/// cross-session FTS), seed-bucket ordered, deduplicated against the pool,
/// per-bucket capped so hub entities cannot starve sibling seeds.
#[allow(clippy::too_many_arguments)]
pub(crate) fn bridge_passages(
    store: &Store,
    query: &str,
    projects: &[String],
    as_of: &str,
    query_scope: &str,
    l3_top: &[(String, String)],
    hybrid_view: Option<&CorpusView>,
    visible_entities: &mut HashSet<String>,
) -> Result<Vec<BridgeCandidate>, StoreError> {
    let eligible = eligible_revisions(store, projects, as_of, query_scope)?;
    let terms = query_terms(query);
    let top3_ids: Vec<String> = l3_top.iter().map(|(pid, _)| pid.clone()).collect();
    let top3_revs: HashSet<String> = hybrid_view
        .map(|v| {
            v.candidates
                .iter()
                .filter(|c| top3_ids.iter().any(|t| t == &c.passage_id))
                .map(|c| c.revision.clone())
                .collect()
        })
        .unwrap_or_default();
    // Uncovered query terms: absent from every top-3 L3 passage.
    let mut uncovered: Vec<String> = Vec::new();
    {
        let top3_tokens: HashSet<String> = l3_top.iter().flat_map(|(_, text)| stemmed_tokens(text)).collect();
        for t in &terms {
            if !top3_tokens.contains(t) && !uncovered.contains(t) {
                uncovered.push(t.clone());
            }
        }
    }

    // ---- Bridge A: bounded query-seed-attributed structured traversal ----
    // Primary query seeds (entities resolved directly from the query) are
    // the ONLY attribution roots. Pivot seeds grounded in the top-3 L3
    // passages expand discovery but NEVER acquire primary attribution — an
    // unrelated distractor sitting in l3_top[2] cannot pollute per-entity
    // balancing downstream.
    let primary_seeds = graph_read::resolve_query_entities_indexed(store, query, projects, 8)?;
    let mut pivot_seeds: Vec<String> = Vec::new();
    if !top3_ids.is_empty() {
        let grounded = graph_read::entities_grounded_in_passages(store, &top3_ids, projects, as_of, query_scope)?;
        for e in grounded {
            if primary_seeds.len() + pivot_seeds.len() >= 8 {
                break;
            }
            if !primary_seeds.contains(&e) && !pivot_seeds.contains(&e) {
                pivot_seeds.push(e);
            }
        }
    }
    let top3_set: HashSet<&str> = top3_ids.iter().map(String::as_str).collect();
    let mut tagged: Vec<BridgeCandidate> = Vec::new();
    if !primary_seeds.is_empty() || !pivot_seeds.is_empty() {
        tagged = structured_traversal(
            store, &primary_seeds, &pivot_seeds, &uncovered, projects, as_of, query_scope,
            &top3_set, &top3_revs, visible_entities,
        )?;
    }

    // ---- Bridge B: uncovered-facet salient-entity cross-session ----
    let mut entity_terms: Vec<String> = Vec::new();
    {
        let query_tokens: HashSet<String> = terms.iter().cloned().collect();
        for (_, text) in l3_top {
            for ent in salient_entities(text, &query_tokens) {
                if entity_terms.len() >= 6 {
                    break;
                }
                if !entity_terms.contains(&ent) {
                    entity_terms.push(ent);
                }
            }
        }
    }
    if !entity_terms.is_empty() && !uncovered.is_empty() {
        let entq = entity_terms.iter().map(|t| format!("\"{}\"", t.replace('"', ""))).collect::<Vec<_>>().join(" OR ");
        let unq = uncovered.iter().map(|t| format!("\"{}\"", t.replace('"', ""))).collect::<Vec<_>>().join(" OR ");
        let q = format!("({entq}) AND ({unq})");
        // Terms arrive pre-quoted with embedded quotes stripped, so the
        // MATCH expression is well-formed by construction — any failure
        // here is real storage corruption, propagated, never swallowed.
        let mut stmt = store.conn.prepare(
            "SELECT f.passage_id, bm25(passages_fts) AS score, p.revision FROM passages_fts f
             JOIN passages p ON p.id = f.passage_id
             WHERE passages_fts MATCH ?1
             ORDER BY score ASC, f.passage_id ASC
             LIMIT 40",
        )?;
        let rows = stmt.query_map(rusqlite::params![q], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?, row.get::<_, String>(2)?))
        })?;
        let mut cross: Vec<String> = Vec::new();
        let mut same: Vec<String> = Vec::new();
        for row in rows {
            let row = row?;
            if !eligible.contains_key(&row.2) {
                continue;
            }
            if top3_revs.contains(&row.2) {
                same.push(row.0);
            } else {
                cross.push(row.0);
            }
        }
        // Cross-session bridges outrank same-session reinforcement.
        for pid in cross.into_iter().chain(same) {
            if !tagged.iter().any(|c| c.passage_id == pid) {
                tagged.push(BridgeCandidate { passage_id: pid, seed_entity_id: None, hop_depth: 0, priority: 0, structured_query_seed: false, conflicted: false });
            }
        }
    }
    // Multi-entity overlap via passage_entities (shared >= 2, different revision).
    if !entity_terms.is_empty() {
        let marks = entity_terms.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT pe.passage_id, COUNT(DISTINCT pe.entity) AS shared, p.revision FROM passage_entities pe
             JOIN passages p ON p.id = pe.passage_id
             WHERE pe.entity IN ({marks}) GROUP BY pe.passage_id
             HAVING shared >= 2 ORDER BY shared DESC, pe.passage_id ASC LIMIT 40"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = entity_terms.iter().map(|e| e as &dyn rusqlite::types::ToSql).collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(2)?))
        })?;
        for row in rows {
            let row = row?;
            if !eligible.contains_key(&row.1) || top3_revs.contains(&row.1) {
                continue;
            }
            if !tagged.iter().any(|c| c.passage_id == row.0) {
                tagged.push(BridgeCandidate { passage_id: row.0, seed_entity_id: None, hop_depth: 0, priority: 0, structured_query_seed: false, conflicted: false });
            }
        }
    }

    // Deterministic discovery order: grouped by seed bucket (primary seeds
    // in query-resolution order first, the unattributed bucket last), then
    // depth-tiered (hop_depth DESC, priority DESC, passage_id ASC) within
    // each bucket — exactly the ordering entity-balanced admission
    // round-robins over, so
    // one high-degree hub entity can never crowd a second seed's bridges
    // out of the discovered set. Per-bucket discovery is capped at 8 so the
    // total stays bounded (<= 8 seeds + unattributed) without global
    // starvation.
    let mut seed_order: Vec<Option<String>> = primary_seeds.iter().map(|s| Some(s.clone())).collect();
    seed_order.push(None);
    let mut bucketed: Vec<BridgeCandidate> = Vec::new();
    for seed in &seed_order {
        let mut bucket: Vec<BridgeCandidate> = tagged.iter().filter(|c| c.seed_entity_id == *seed).cloned().collect();
        // Depth-tiered ordering: deeper chain evidence (the hop-2/hop-3
        // terminals a multi-hop question actually requires) ALWAYS sorts
        // ahead of hop-1 facts — a 12-fact hub entity's noise memberships
        // (all hop_depth 1) can never crowd its terminal bridge out of the
        // bucket. Priority and passage id break ties within a hop tier.
        bucket.sort_by(|a, b| b.hop_depth.cmp(&a.hop_depth).then(b.priority.cmp(&a.priority)).then(a.passage_id.cmp(&b.passage_id)));
        // The per-bucket discovery cap stays strictly ABOVE the admission
        // cap (8): admission round-robin — not discovery truncation — is the
        // binding constraint, so the funnel's DroppedAtBridgeAdmission stage
        // measures genuine admission overflow rather than discovery noise.
        bucket.truncate(12);
        bucketed.extend(bucket);
    }
    // Pivot-only candidates (seed resolved to a pivot, attribution None is
    // already covered above) plus any seed bucket not in primary order
    // (defensive: unreachable by construction) append in the same order.
    let tagged_pids: Vec<String> = bucketed.iter().map(|c| c.passage_id.clone()).collect();
    let final_revs = batch_revisions(store, &tagged_pids)?;
    let mut out: Vec<BridgeCandidate> = Vec::new();
    for cand in bucketed {
        if out.iter().any(|c| c.passage_id == cand.passage_id) {
            continue;
        }
        // Strict final eligibility: the passage's revision must be visible
        // to this caller at this as_of — zero revoked/superseded/foreign/
        // future evidence can ever bridge.
        let rev_ok = final_revs.get(&cand.passage_id).map(|rev| eligible.contains_key(rev)).unwrap_or(false);
        if rev_ok {
            out.push(cand);
        }
    }
    // NOTE: candidates already resident in the hybrid pool are NOT dropped —
    // dense recall semantically pools near-identical bridge passages on any
    // non-trivial corpus, so dropping pool-resident candidates would strip
    // their truth-verified structured attribution exactly when it matters.
    // Hydration deduplicates physically; the metadata is what admission and
    // selection consume.
    let _ = hybrid_view;
    Ok(out)
}
