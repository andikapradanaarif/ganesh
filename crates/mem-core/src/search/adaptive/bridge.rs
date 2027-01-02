//! L4 bridge resolution and candidate hydration. Every fact/edge/entity
//! read flows through `facts::graph_read` — the single effective-truth
//! owner — so scope dominance, historical valid-time projection,
//! retractions, edge-revision eligibility and complete conjunctive support
//! groups hold exactly as M3.6-C specifies. Passage hydration batches its
//! SQL and re-validates revision eligibility per row: nothing restricted,
//! revoked, superseded, future-dated or foreign can ever enter the pool.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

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
    /// True only for depth-1 passages supporting the ACTIVE chain-root
    /// link — the hop-1 fact whose object entity actually led to depth >= 2
    /// chain evidence for the same seed. Selection prefers these as the
    /// seed's direct grounding over arbitrary hop-1 hub noise, because they
    /// are the one hop-1 passage the chain genuinely passes through.
    pub chain_root: bool,
    /// Canonical claim signatures (`subject_entity_id|predicate|object`) of
    /// every truth-resolved fact emitting this passage. Lets near-duplicate
    /// suppression distinguish duplicate evidence of the SAME claim from
    /// distinct claims that share seed/depth/non-conflicted metadata (such
    /// as mirrored directional pairs: "Alice manages Carol" vs "Carol
    /// manages Alice").
    pub claim_signatures: BTreeSet<String>,
    /// Unresolved conflict-group membership (F1): maps canonical conflict
    /// group id (`project|subject_entity_id|predicate`) to the claim
    /// signature(s) of conflicted facts emitted on this passage. Enables
    /// atomic group reservation and the universal post-selection conflict gate.
    pub conflict_groups: BTreeMap<String, BTreeSet<String>>,
}

/// Canonical identity of a truth-resolved fact claim for duplicate-evidence
/// comparison. Uses entity IDs when resolved so alias spellings collapse to
/// the same claim, and falls back to normalized `object_text` otherwise.
fn fact_claim_signature(fact: &graph_read::EffectiveFact) -> String {
    let obj = fact
        .object_entity_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("ent:{s}"))
        .unwrap_or_else(|| format!("txt:{}", fact.object_text.trim().to_ascii_lowercase()));
    format!("{}|{}|{obj}", fact.subject_entity_id, fact.predicate.trim().to_ascii_lowercase())
}

/// Canonical conflict-group identity for an unresolved contradicted slot (F1).
fn fact_conflict_group_id(fact: &graph_read::EffectiveFact) -> String {
    format!("{}|{}|{}", fact.project, fact.subject_entity_id, fact.predicate)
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
/// Merge one re-emission into already-recorded bridge provenance (M8):
/// conflict evidence is cumulative — a passage emitted once through a
/// conflicted fact and once through a clean one is still conflict evidence,
/// because the truth pipeline never settled the contradiction. Attribution
/// upgrades from unattributed to query-seed-attributed exactly once (a pivot
/// can resolve a terminal before the primary chain reaches it), and the hop
/// depth keeps the DEEPER chain position when the same seed reaches the same
/// passage at multiple depths — depth-tiered ordering downstream keys on the
/// strongest chain position the truth pipeline verified.
fn merge_bridge_provenance(
    entry: &mut BridgeCandidate,
    origin: &Option<String>,
    depth: u8,
    priority: i64,
    conflict_group: Option<&str>,
    claim_sig: &str,
) {
    let conflicted = conflict_group.is_some();
    entry.conflicted |= conflicted;
    entry.claim_signatures.insert(claim_sig.to_string());
    if let Some(gid) = conflict_group {
        entry.conflict_groups.entry(gid.to_string()).or_default().insert(claim_sig.to_string());
    }
    match (&entry.seed_entity_id, origin) {
        (None, Some(_)) => {
            entry.seed_entity_id = origin.clone();
            entry.hop_depth = depth;
            entry.structured_query_seed = true;
        }
        (Some(existing), Some(new)) if existing == new => {
            entry.hop_depth = entry.hop_depth.max(depth);
        }
        _ => {}
    }
    entry.priority = entry.priority.max(priority);
}

/// Inputs shared across one L4 bridge-discovery pass. Passing pre-resolved
/// `primary_seeds` ensures query entities are resolved exactly once per L4
/// pass (in the adaptive driver) rather than twice.
pub(crate) struct BridgeRequest<'a> {
    pub query: &'a str,
    pub primary_seeds: &'a [String],
    pub projects: &'a [String],
    pub as_of: &'a str,
    pub query_scope: &'a str,
    pub l3_top: &'a [(String, String)],
    pub hybrid_view: Option<&'a CorpusView>,
}

struct TraversalContext<'a> {
    req: &'a BridgeRequest<'a>,
    pivot_seeds: &'a [String],
    uncovered: &'a [String],
    top3_set: &'a HashSet<&'a str>,
    top3_rev_set: &'a HashSet<String>,
}

fn structured_traversal(
    store: &Store,
    tctx: &TraversalContext<'_>,
    visible_entities: &mut HashSet<String>,
    chain_provenance: &mut HashMap<String, BridgeCandidate>,
) -> Result<Vec<BridgeCandidate>, StoreError> {
    let primary_seeds = tctx.req.primary_seeds;
    let pivot_seeds = tctx.pivot_seeds;
    let uncovered = tctx.uncovered;
    let projects = tctx.req.projects;
    let as_of = tctx.req.as_of;
    let query_scope = tctx.req.query_scope;
    let top3_set = tctx.top3_set;
    let top3_rev_set = tctx.top3_rev_set;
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
    let mut out_index: HashMap<String, usize> = HashMap::new();
    let mut conflicted_objects: HashSet<String> = HashSet::new();
    // Chain-root link tracking (M5): pid_link_objects records, for every
    // depth-1 subject-anchored emission, which (seed, object) link the
    // supporting fact represents; deep_links records which (seed, entity)
    // pairs genuinely produced depth >= 2 chain evidence. A depth-1 passage
    // is the seed's chain-root link exactly when one of its link objects
    // later produced deep evidence — the distinction between the hop-1
    // passage the chain passes through and arbitrary hop-1 hub noise.
    let mut pid_link_objects: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut deep_links: HashSet<(String, String)> = HashSet::new();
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
        let mut next_frontier_set: HashSet<String> = HashSet::new();
        let mut seen_fpids: HashSet<&str> = HashSet::new();
        let mut all_fpids: Vec<String> = Vec::new();
        for f in &effective {
            for pid in &f.passage_ids {
                if seen_fpids.insert(pid.as_str()) {
                    all_fpids.push(pid.clone());
                }
            }
        }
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
            // Forward (subject-anchored) at this depth ONLY when the fact's
            // subject belongs to the current frontier. Checking
            // `emission_attribution` alone also matched already-visited
            // upstream subjects when a downstream frontier entity pulled the
            // same edge back through its object slot — promoting depth-1
            // links to depth 2 (erasing `chain_root` and breaking direct
            // grounding) and promoting depth-2 terminals to depth 3.
            let (mut origin, subject_anchored) = if seed_set.contains(fact.subject_entity_id.as_str()) {
                (emission_attribution.get(&fact.subject_entity_id).cloned().flatten(), true)
            } else if let Some(obj) = fact.object_entity_id.as_ref().filter(|o| seed_set.contains(o.as_str())) {
                (emission_attribution.get(obj).cloned().flatten(), false)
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
            let claim_sig = fact_claim_signature(fact);
            let conflict_group = (fact.status == "conflicted").then(|| fact_conflict_group_id(fact));
            for pid in &fact.passage_ids {
                if origin.is_none() && conflicted_objects.contains(&fact.subject_entity_id) {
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
                // Chain provenance is recorded for EVERY truth-resolved
                // structured chain passage — including passages already in
                // l3_top[..3]. F2: depth >= 2 deep_links record regardless of
                // object_entity_id so plain-text literal terminals mark their
                // hop-1 link as chain_root identically to entity terminals.
                let conflicted_fact = conflict_group.is_some();
                if subject_anchored {
                    if let Some(seed) = origin.as_ref() {
                        if depth == 1 {
                            if let Some(obj) = fact.object_entity_id.as_ref() {
                                let entry = pid_link_objects.entry(pid.clone()).or_default();
                                let pair = (seed.clone(), obj.clone());
                                if !entry.contains(&pair) {
                                    entry.push(pair);
                                }
                            }
                        } else {
                            deep_links.insert((seed.clone(), fact.subject_entity_id.clone()));
                        }
                    }
                }
                let init_groups = || {
                    let mut m = BTreeMap::new();
                    if let Some(gid) = conflict_group.as_ref() {
                        m.insert(gid.clone(), BTreeSet::from([claim_sig.clone()]));
                    }
                    m
                };
                match chain_provenance.get_mut(pid) {
                    Some(entry) => merge_bridge_provenance(entry, &origin, depth, prio, conflict_group.as_deref(), &claim_sig),
                    None => {
                        chain_provenance.insert(pid.clone(), BridgeCandidate {
                            passage_id: pid.clone(),
                            seed_entity_id: origin.clone(),
                            hop_depth: depth,
                            priority: prio,
                            structured_query_seed: origin.is_some(),
                            conflicted: conflicted_fact,
                            chain_root: false,
                            claim_signatures: BTreeSet::from([claim_sig.clone()]),
                            conflict_groups: init_groups(),
                        });
                    }
                }
                if top3_set.contains(pid.as_str()) {
                    continue;
                }
                if let Some(&pos) = out_index.get(pid) {
                    merge_bridge_provenance(&mut out[pos], &origin, depth, prio, conflict_group.as_deref(), &claim_sig);
                    continue;
                }
                out_index.insert(pid.clone(), out.len());
                out.push(BridgeCandidate {
                    passage_id: pid.clone(),
                    seed_entity_id: origin.clone(),
                    hop_depth: depth,
                    priority: prio,
                    structured_query_seed: origin.is_some(),
                    conflicted: conflicted_fact,
                    chain_root: false,
                    claim_signatures: BTreeSet::from([claim_sig.clone()]),
                    conflict_groups: init_groups(),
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
                    if expand && !next_frontier_set.contains(obj) {
                        let count = per_origin.entry(origin.clone()).or_insert(0);
                        if *count < 6 && next_frontier.len() < 16 {
                            *count += 1;
                            if origin.is_some() {
                                attribution.insert(obj.clone(), origin.clone());
                            } else {
                                attribution.entry(obj.clone()).or_insert(None);
                            }
                            next_frontier_set.insert(obj.clone());
                            next_frontier.push(obj.clone());
                        }
                    }
                }
            }
        }
        frontier = next_frontier;
    }
    // Chain-root resolution: a depth-1 candidate is the seed's active
    // chain-root link when the object entity its fact links to genuinely
    // produced depth >= 2 chain evidence for the same seed. Both the
    // discovery vector and the provenance record carry the mark so
    // selection can prefer the chain-root passage as direct grounding.
    let mark_root = |cand: &mut BridgeCandidate| {
        if cand.hop_depth != 1 || cand.chain_root {
            return;
        }
        if let Some(links) = pid_link_objects.get(&cand.passage_id) {
            if links.iter().any(|pair| deep_links.contains(pair)) {
                cand.chain_root = true;
            }
        }
    };
    for cand in out.iter_mut() {
        mark_root(cand);
    }
    for cand in chain_provenance.values_mut() {
        mark_root(cand);
    }
    Ok(out)
}

/// Bridge A (structured entity/fact/edge expansion through
/// `facts::graph_read`) + Bridge B (uncovered-facet salient-entity
/// cross-session FTS), seed-bucket ordered, deduplicated against the pool,
/// per-bucket capped so hub entities cannot starve sibling seeds.
fn append_bridge_b_candidates(
    store: &Store,
    terms: &[String],
    uncovered: &[String],
    l3_top: &[(String, String)],
    eligible: &HashMap<String, RevisionMeta>,
    top3_revs: &HashSet<String>,
    push: &mut dyn FnMut(String),
) -> Result<(), StoreError> {
    let mut entity_terms: Vec<String> = Vec::new();
    let mut entity_term_set: HashSet<String> = HashSet::new();
    let query_tokens: HashSet<String> = terms.iter().cloned().collect();
    for (_, text) in l3_top {
        for ent in salient_entities(text, &query_tokens) {
            if entity_terms.len() >= 6 {
                break;
            }
            if entity_term_set.insert(ent.clone()) {
                entity_terms.push(ent);
            }
        }
    }
    if !entity_terms.is_empty() && !uncovered.is_empty() {
        let entq = entity_terms.iter().map(|t| format!("\"{}\"", t.replace('"', ""))).collect::<Vec<_>>().join(" OR ");
        let unq = uncovered.iter().map(|t| format!("\"{}\"", t.replace('"', ""))).collect::<Vec<_>>().join(" OR ");
        let q = format!("({entq}) AND ({unq})");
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
        for pid in cross.into_iter().chain(same) {
            push(pid);
        }
    }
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
            push(row.0);
        }
    }
    Ok(())
}

/// Legacy single-hop Bridge A + Bridge B discovery for non-MultiHop L4
/// escalations (F4): exact pre-PR #265 semantics (no depth-2/3 expansion,
/// no balanced admission, no structured context, pool-resident skipped,
/// capped at 12 discovered / 6 admitted).
pub(crate) fn legacy_single_hop_bridge_passages(
    store: &Store,
    req: &BridgeRequest<'_>,
) -> Result<Vec<String>, StoreError> {
    let eligible = eligible_revisions(store, req.projects, req.as_of, req.query_scope)?;
    let terms = query_terms(req.query);
    let top3_ids: Vec<String> = req.l3_top.iter().map(|(pid, _)| pid.clone()).collect();
    let top3_set: HashSet<&str> = top3_ids.iter().map(String::as_str).collect();
    let top3_revs: HashSet<String> = req
        .hybrid_view
        .map(|v| v.candidates.iter().filter(|c| top3_set.contains(c.passage_id.as_str())).map(|c| c.revision.clone()).collect())
        .unwrap_or_default();
    let mut uncovered: Vec<String> = Vec::new();
    let mut seen_uncovered: HashSet<&str> = HashSet::new();
    let top3_tokens: HashSet<String> = req.l3_top.iter().flat_map(|(_, text)| stemmed_tokens(text)).collect();
    for t in &terms {
        if !top3_tokens.contains(t) && seen_uncovered.insert(t.as_str()) {
            uncovered.push(t.clone());
        }
    }
    let mut seeds: Vec<String> = req.primary_seeds.to_vec();
    let mut seed_set_owned: HashSet<String> = seeds.iter().cloned().collect();
    if !top3_ids.is_empty() {
        let grounded = graph_read::entities_grounded_in_passages(store, &top3_ids, req.projects, req.as_of, req.query_scope)?;
        for e in grounded {
            if seeds.len() >= 8 {
                break;
            }
            if seed_set_owned.insert(e.clone()) {
                seeds.push(e);
            }
        }
    }
    let mut tagged: Vec<(String, i64)> = Vec::new();
    let mut seen_tagged: HashSet<String> = HashSet::new();
    if !seeds.is_empty() {
        let read = BridgeRead { seeds: &seeds, uncovered_terms: &uncovered, projects: req.projects, as_of: req.as_of, scope: req.query_scope };
        let effective = graph_read::effective_bridge_graph(store, &read)?;
        let mut seen_fpids: HashSet<&str> = HashSet::new();
        let mut all_fpids: Vec<String> = Vec::new();
        for f in &effective {
            for pid in &f.passage_ids {
                if seen_fpids.insert(pid.as_str()) {
                    all_fpids.push(pid.clone());
                }
            }
        }
        let revmap = batch_revisions(store, &all_fpids)?;
        let seed_set: HashSet<&str> = seeds.iter().map(String::as_str).collect();
        for fact in &effective {
            let connects_two = seed_set.contains(fact.subject_entity_id.as_str())
                && fact.object_entity_id.as_deref().is_some_and(|o| seed_set.contains(o) && o != fact.subject_entity_id);
            let object_lower = fact.object_text.to_ascii_lowercase();
            let carries_uncovered = uncovered.iter().any(|t| object_lower.contains(t.as_str()));
            for pid in &fact.passage_ids {
                if top3_set.contains(pid.as_str()) || !seen_tagged.insert(pid.clone()) {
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
                if !rev.is_empty() && !top3_revs.contains(&rev) {
                    prio += 1;
                }
                tagged.push((pid.clone(), prio));
            }
        }
    }
    let mut push = |pid: String| {
        if seen_tagged.insert(pid.clone()) {
            tagged.push((pid, 0));
        }
    };
    append_bridge_b_candidates(store, &terms, &uncovered, req.l3_top, &eligible, &top3_revs, &mut push)?;
    tagged.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let in_pool: HashSet<String> = req
        .hybrid_view
        .map(|v| v.candidates.iter().map(|c| c.passage_id.clone()).collect())
        .unwrap_or_default();
    let tagged_pids: Vec<String> = tagged.iter().map(|(p, _)| p.clone()).collect();
    let final_revs = batch_revisions(store, &tagged_pids)?;
    let mut out: Vec<String> = Vec::new();
    let mut out_seen: HashSet<String> = HashSet::new();
    for (pid, _) in tagged {
        if out.len() >= 12 {
            break;
        }
        if in_pool.contains(&pid) || !out_seen.insert(pid.clone()) {
            continue;
        }
        if final_revs.get(&pid).is_some_and(|rev| eligible.contains_key(rev)) {
            out.push(pid);
        }
    }
    Ok(out)
}

pub(crate) fn bridge_passages(
    store: &Store,
    req: &BridgeRequest<'_>,
    visible_entities: &mut HashSet<String>,
    chain_provenance: &mut HashMap<String, BridgeCandidate>,
) -> Result<Vec<BridgeCandidate>, StoreError> {
    let eligible = eligible_revisions(store, req.projects, req.as_of, req.query_scope)?;
    let terms = query_terms(req.query);
    let top3_ids: Vec<String> = req.l3_top.iter().map(|(pid, _)| pid.clone()).collect();
    let top3_set: HashSet<&str> = top3_ids.iter().map(String::as_str).collect();
    let top3_revs: HashSet<String> = req
        .hybrid_view
        .map(|v| {
            v.candidates
                .iter()
                .filter(|c| top3_set.contains(c.passage_id.as_str()))
                .map(|c| c.revision.clone())
                .collect()
        })
        .unwrap_or_default();
    // Uncovered query terms: absent from every top-3 L3 passage.
    let mut uncovered: Vec<String> = Vec::new();
    let mut seen_uncovered: HashSet<&str> = HashSet::new();
    let top3_tokens: HashSet<String> = req.l3_top.iter().flat_map(|(_, text)| stemmed_tokens(text)).collect();
    for t in &terms {
        if !top3_tokens.contains(t) && seen_uncovered.insert(t.as_str()) {
            uncovered.push(t.clone());
        }
    }

    // ---- Bridge A: bounded query-seed-attributed structured traversal ----
    let primary_seeds = req.primary_seeds;
    let primary_set: HashSet<&str> = primary_seeds.iter().map(String::as_str).collect();
    let mut pivot_seeds: Vec<String> = Vec::new();
    let mut pivot_set: HashSet<String> = HashSet::new();
    if !top3_ids.is_empty() {
        let grounded = graph_read::entities_grounded_in_passages(store, &top3_ids, req.projects, req.as_of, req.query_scope)?;
        for e in grounded {
            if primary_seeds.len() + pivot_seeds.len() >= 8 {
                break;
            }
            if !primary_set.contains(e.as_str()) && pivot_set.insert(e.clone()) {
                pivot_seeds.push(e);
            }
        }
    }
    let mut tagged: Vec<BridgeCandidate> = Vec::new();
    if !primary_seeds.is_empty() || !pivot_seeds.is_empty() {
        let tctx = TraversalContext {
            req,
            pivot_seeds: &pivot_seeds,
            uncovered: &uncovered,
            top3_set: &top3_set,
            top3_rev_set: &top3_revs,
        };
        tagged = structured_traversal(store, &tctx, visible_entities, chain_provenance)?;
    }
    let mut tagged_pids: HashSet<String> = tagged.iter().map(|c| c.passage_id.clone()).collect();

    // ---- Bridge B: uncovered-facet salient-entity cross-session ----
    let mut push = |pid: String| {
        if tagged_pids.insert(pid.clone()) {
            tagged.push(BridgeCandidate {
                passage_id: pid,
                seed_entity_id: None,
                hop_depth: 0,
                priority: 0,
                structured_query_seed: false,
                conflicted: false,
                chain_root: false,
                claim_signatures: BTreeSet::new(),
                conflict_groups: BTreeMap::new(),
            });
        }
    };
    append_bridge_b_candidates(store, &terms, &uncovered, req.l3_top, &eligible, &top3_revs, &mut push)?;

    // Deterministic discovery order: grouped by seed bucket (primary seeds
    // in query-resolution order first, the unattributed bucket last), then
    // depth-tiered (hop_depth DESC, priority DESC, passage_id ASC) within
    // each bucket.
    let mut seed_order: Vec<Option<String>> = primary_seeds.iter().map(|s| Some(s.clone())).collect();
    seed_order.push(None);
    let mut bucketed: Vec<BridgeCandidate> = Vec::new();
    for seed in &seed_order {
        let mut bucket: Vec<BridgeCandidate> = tagged.iter().filter(|c| c.seed_entity_id == *seed).cloned().collect();
        bucket.sort_by(|a, b| b.hop_depth.cmp(&a.hop_depth).then(b.priority.cmp(&a.priority)).then(a.passage_id.cmp(&b.passage_id)));
        bucket.truncate(12);
        bucketed.extend(bucket);
    }
    let bucket_pids: Vec<String> = bucketed.iter().map(|c| c.passage_id.clone()).collect();
    let final_revs = batch_revisions(store, &bucket_pids)?;
    let mut out: Vec<BridgeCandidate> = Vec::new();
    let mut out_seen: HashSet<String> = HashSet::new();
    for cand in bucketed {
        if !out_seen.insert(cand.passage_id.clone()) {
            continue;
        }
        let rev_ok = final_revs.get(&cand.passage_id).map(|rev| eligible.contains_key(rev)).unwrap_or(false);
        if rev_ok {
            out.push(cand);
        }
    }
    let _ = req.hybrid_view;
    Ok(out)
}
