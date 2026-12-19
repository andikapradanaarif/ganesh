use crate::types::{CitationOpen, SourceInfo};
use rusqlite::params;
use super::*;


/// One access decision for passages, citations and derived output. M1 admits a
/// single public scope visible to every caller; the check is applied both when
/// returning passages and again when opening citations.
pub fn permitted(_caller: &str, scope: &str) -> bool {
    scope == "public"
}


// ============================ M2 lifecycle ============================

/// Revision metadata needed for eligibility decisions.
#[derive(Debug, Clone)]
pub struct RevisionMeta {
    pub revision: String,
    pub article_id: String,
    pub effective_from: Option<String>,
    pub effective_until: Option<String>,
    pub occurred_at: Option<String>,
    pub author: String,
    pub source_type: String,
    pub project: String,
    pub scope: String,
    pub authority: i64,
    pub supersedes: Option<String>,
    pub supersede_mode: String,
    pub claim_key: String,
    pub audience: String,
}


pub(crate) fn csv_contains(csv: &str, item: &str) -> bool {
    csv.split(',').map(|s| s.trim()).any(|s| s == item)
}


/// Visibility of one revision to a caller with the given permitted projects.
/// A revision is visible when any caller project grants access and no
/// revocation row blocks that granting project.
pub fn visible_to(store: &Store, meta: &RevisionMeta, projects: &[String]) -> Result<bool, StoreError> {
    // Collect every distinct granting source for this caller, then require at
    // least one source without a matching revocation row. Keying the revocation
    // check to the granting source is essential: for a public revision the
    // grant comes from "public" itself, so only a (revision, "public")
    // revocation blocks it — checking each caller project instead would let
    // every credentialed caller (who always carries projects beyond the
    // granting one) bypass the revocation entirely.
    let mut sources: Vec<String> = Vec::new();
    if meta.project == "public" || csv_contains(&meta.audience, "public") {
        sources.push("public".to_string());
    }
    for p in projects {
        if meta.project == *p || csv_contains(&meta.audience, p) {
            sources.push(p.clone());
        }
    }
    sources.sort();
    sources.dedup();
    for src_project in &sources {
        let revoked = match store.conn.query_row(
            "SELECT 1 FROM revocations WHERE revision = ?1 AND project = ?2",
            params![meta.revision, src_project],
            |_| Ok(()),
        ) {
            Ok(()) => true,
            Err(rusqlite::Error::QueryReturnedNoRows) => false,
            Err(e) => return Err(e.into()),
        };
        if !revoked {
            return Ok(true);
        }
    }
    Ok(false)
}


/// Bulk revocation load for eligibility computation (issue #228): the
/// per-revision revocation SQL inside `visible_to` cost one round-trip per
/// (revision, granting-project) pair — quadratic read amplification at scale.
/// An error means the load itself failed, in which case the caller must fail
/// closed: assuming zero revocations would fail OPEN, inverting the
/// authorization direction of every revocation in the store.
pub(crate) fn load_revocations(store: &Store) -> Result<std::collections::HashSet<(String, String)>, StoreError> {
    let mut stmt = store
        .conn
        .prepare("SELECT revision, project FROM revocations")?;
    let rows = stmt
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    let mut out = std::collections::HashSet::new();
    for r in rows {
        out.insert(r?);
    }
    Ok(out)
}


/// Set-based visibility: identical decision logic to `visible_to` — same
/// granting-source collection, same ordering, same revocation semantics —
/// evaluated against the bulk-loaded revocation set with zero SQL. The
/// public `visible_to` keeps its signature for single-revision callers
/// (citation opens); the batch path must never pay per-row round-trips.
pub(crate) fn visible_to_with_revocations(
    meta: &RevisionMeta,
    projects: &[String],
    revocations: &std::collections::HashSet<(String, String)>,
) -> bool {
    let mut sources: Vec<String> = Vec::new();
    if meta.project == "public" || csv_contains(&meta.audience, "public") {
        sources.push("public".to_string());
    }
    for p in projects {
        if meta.project == *p || csv_contains(&meta.audience, p) {
            sources.push(p.clone());
        }
    }
    sources.sort();
    sources.dedup();
    sources.iter().any(|src| !revocations.contains(&(meta.revision.clone(), src.clone())))
}


/// Bulk-load normalized audience grants. The legacy revisions.audience CSV
/// is write input/backfill compatibility only; this join table is the one
/// authorization representation every eligibility reader consumes. Loading
/// it once also preserves the batch-eligibility cost model — no per-row SQL.
pub(crate) fn load_revision_audiences(store: &Store) -> Result<std::collections::HashMap<String, Vec<String>>, StoreError> {
    let mut stmt = store
        .conn
        .prepare("SELECT revision, project FROM revision_audiences ORDER BY revision, project")?;
    let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    let mut out: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for row in rows {
        let (revision, project) = row?;
        let vals = out.entry(revision).or_default();
        if !vals.contains(&project) {
            vals.push(project);
        }
    }
    Ok(out)
}


/// Every revision row in the store with its lifecycle metadata. The returned
/// `audience` string is a sequence-safe presentation encoding synthesized
/// FROM `revision_audiences`; it is never read from the legacy CSV column.
pub fn all_revision_meta(store: &Store) -> Result<Vec<RevisionMeta>, StoreError> {
    store.all_revision_meta_calls.set(store.all_revision_meta_calls.get() + 1);
    let audiences = load_revision_audiences(store)?;
    let mut stmt = store.conn.prepare(
        "SELECT revision, article_id, effective_from, effective_until, occurred_at,
                author, source_type, project, scope, authority, supersedes, supersede_mode, claim_key
         FROM revisions",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(RevisionMeta {
            revision: row.get(0)?,
            article_id: row.get(1)?,
            effective_from: row.get(2)?,
            effective_until: row.get(3)?,
            occurred_at: row.get(4)?,
            author: row.get::<_, String>(5)?,
            source_type: row.get::<_, String>(6)?,
            project: row.get::<_, String>(7)?,
            scope: row.get::<_, String>(8)?,
            authority: row.get(9)?,
            supersedes: row.get(10)?,
            supersede_mode: row.get::<_, String>(11)?,
            claim_key: row.get::<_, String>(12)?,
            audience: {
                let revision = row.get::<_, String>(0)?;
                audiences.get(&revision).cloned().unwrap_or_default().join(",")
            },
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}



/// Single-revision metadata load by primary key — the targeted counterpart of
/// `all_revision_meta` for citation opens (F9). The audience string is
/// synthesized from `revision_audiences` with the exact same ordering, dedup
/// and join encoding as the bulk loader, so visibility decisions are
/// bit-identical.
pub(crate) fn revision_meta_one(store: &Store, revision: &str) -> Result<Option<RevisionMeta>, StoreError> {
    let mut audience: Vec<String> = Vec::new();
    {
        let mut stmt = store
            .conn
            .prepare("SELECT project FROM revision_audiences WHERE revision = ?1 ORDER BY project")?;
        let rows = stmt.query_map(params![revision], |row| row.get::<_, String>(0))?;
        for row in rows {
            let p = row?;
            if !audience.contains(&p) {
                audience.push(p);
            }
        }
    }
    let row = store.conn.query_row(
        "SELECT revision, article_id, effective_from, effective_until, occurred_at,
                author, source_type, project, scope, authority, supersedes, supersede_mode, claim_key
         FROM revisions WHERE revision = ?1",
        params![revision],
        |row| {
            Ok(RevisionMeta {
                revision: row.get(0)?,
                article_id: row.get(1)?,
                effective_from: row.get(2)?,
                effective_until: row.get(3)?,
                occurred_at: row.get(4)?,
                author: row.get::<_, String>(5)?,
                source_type: row.get::<_, String>(6)?,
                project: row.get::<_, String>(7)?,
                scope: row.get::<_, String>(8)?,
                authority: row.get(9)?,
                supersedes: row.get(10)?,
                supersede_mode: row.get::<_, String>(11)?,
                claim_key: row.get::<_, String>(12)?,
                audience: audience.join(","),
            })
        },
    );
    match row {
        Ok(m) => Ok(Some(m)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}


/// Targeted supersession test for citation opens (F9): whether `target` is
/// superseded under the unscoped (broad-read) rule, computed by walking
/// REVERSE supersedes edges from the target instead of scanning every
/// revision in the store. Exactly mirrors the forward chain semantics of
/// `eligibility_compute` at query_scope = "":
///
/// - Forward: every visible+temporal live revision is a chain head; the walk
///   crosses link X->Y only when `supersedes_in_scope(X, "")` holds (full
///   mode or unscoped partial), marking every reached target. Intermediates
///   propagate linkage whether or not they are themselves visible or even
///   live (tombstones carry the chain across deletions).
/// - Reverse: a node is superseded iff some reverse chain reaches a live,
///   caller-visible revision across in-scope links. Because citation opens
///   always evaluate at as_of = None, temporal admission is trivially true
///   and visibility is the only head gate — matching the unfiltered head set
///   exactly. Cycle safety comes from the visited set; self/mutual cycles
///   mark their members exactly as the forward walk does because the target
///   itself is never pre-seeded into the visited set.
pub(crate) fn is_superseded_unscoped(store: &Store, target: &str, projects: &[String]) -> Result<bool, StoreError> {
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stack: Vec<String> = vec![target.to_string()];
    while let Some(node) = stack.pop() {
        // Reverse edges authored by live revisions.
        let live_children: Vec<String> = {
            let mut stmt = store
                .conn
                .prepare("SELECT revision FROM revisions WHERE supersedes = ?1")?;
            let rows = stmt.query_map(params![node], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for child in live_children {
            if !visited.insert(child.clone()) {
                continue;
            }
            let Some(meta) = revision_meta_one(store, &child)? else { continue };
            if !supersedes_in_scope(&meta, "") {
                continue;
            }
            if visible_to(store, &meta, projects)? {
                return Ok(true);
            }
            stack.push(child);
        }
        // Reverse edges carried by deletion tombstones: never heads (a
        // tombstone is not a live revision), but valid linkage across the gap.
        let tomb_children: Vec<(String, String, String)> = {
            let mut stmt = store
                .conn
                .prepare("SELECT revision, supersede_mode, scope FROM revision_tombstones WHERE supersedes = ?1")?;
            let rows = stmt.query_map(params![node], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for (child, mode, scope) in tomb_children {
            if !visited.insert(child.clone()) {
                continue;
            }
            let tomb_meta = RevisionMeta {
                revision: child.clone(),
                article_id: String::new(),
                effective_from: None,
                effective_until: None,
                occurred_at: None,
                author: String::new(),
                source_type: String::new(),
                project: String::new(),
                scope,
                authority: 0,
                supersedes: Some(node.clone()),
                supersede_mode: mode,
                claim_key: String::new(),
                audience: String::new(),
            };
            if !supersedes_in_scope(&tomb_meta, "") {
                continue;
            }
            stack.push(child);
        }
    }
    Ok(false)
}


/// Targeted support-grounding evaluation for citation opens (F9): the exact
/// least-fixed-point grounding semantics of `eligibility_compute`, evaluated
/// only over the support subgraph reachable from the citation's direct links
/// instead of the entire store. Groundedness of any node depends solely on
/// its transitive support closure plus per-node base membership (visible,
/// live, non-superseded in the evaluating view) — both view-relative
/// properties computed node-locally here with the same primitives the full
/// analysis uses — so the restricted fixed point is bit-identical for every
/// node in the closure.
struct TargetedSupportEval<'a> {
    store: &'a Store,
    sups_of: std::collections::HashMap<String, Vec<String>>,
    meta_cache: std::collections::HashMap<String, Option<RevisionMeta>>,
    superseded_cache: std::collections::HashMap<(String, Vec<String>), bool>,
}

/// Closure-size bound for targeted support evaluation (G5): beyond this many
/// discovered nodes the per-node SQL shape (one meta load + one revocation
/// probe + reverse-chain walk per node) loses to the bulk analysis's flat
/// O(V) scans, so the citation path falls back to `eligibility_analysis`
/// wholesale — same bit-identical decision through the reference algorithm
/// itself. At 64 nodes the targeted path is strictly cheaper: roughly three
/// small indexed point queries per node against one full scan of every
/// revision, revocation, audience, tombstone and support row in the store.
const TARGETED_SUPPORT_MAX_NODES: usize = 64;

impl<'a> TargetedSupportEval<'a> {
    /// Explore the transitive support closure of `seeds` (inclusive) with
    /// batched frontier queries. Returns `Ok(None)` the moment the closure
    /// outgrows `TARGETED_SUPPORT_MAX_NODES` — the caller then falls back to
    /// the bulk analysis, so pathological support fan-out never turns one
    /// citation open into unbounded per-node SQL.
    fn explore(store: &'a Store, seeds: &[String]) -> Result<Option<Self>, StoreError> {
        let mut dedup_seeds: Vec<String> = Vec::new();
        let mut seen_seeds: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for s in seeds {
            if seen_seeds.insert(s.as_str()) {
                dedup_seeds.push(s.clone());
            }
        }
        if dedup_seeds.len() > TARGETED_SUPPORT_MAX_NODES {
            return Ok(None);
        }
        let mut sups_of: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
        let mut frontier: Vec<String> = dedup_seeds;
        while !frontier.is_empty() {
            // Discovered-but-unexplored nodes count against the bound too:
            // a frontier explosion must abort before the next batch, not
            // after the damage is done.
            if sups_of.len() + frontier.len() > TARGETED_SUPPORT_MAX_NODES {
                return Ok(None);
            }
            // One batched IN query per frontier level instead of one query
            // per node — frontier fan-out no longer multiplies round trips.
            let marks = std::iter::repeat_n("?", frontier.len()).collect::<Vec<_>>().join(",");
            let sql = format!("SELECT claim_revision, support_revision FROM supports WHERE claim_revision IN ({marks})");
            let mut stmt = store.conn.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(frontier.iter()),
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?;
            let mut per_node: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
            for row in rows {
                let (claim, sup) = row?;
                per_node.entry(claim).or_default().push(sup);
            }
            drop(stmt);
            let mut next: Vec<String> = Vec::new();
            let mut next_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            for node in &frontier {
                let sups = per_node.get(node).cloned().unwrap_or_default();
                for s in &sups {
                    if !sups_of.contains_key(s) && !frontier.contains(s) && next_seen.insert(s.clone()) {
                        next.push(s.clone());
                    }
                }
                sups_of.insert(node.clone(), sups);
            }
            frontier = next;
        }
        Ok(Some(TargetedSupportEval {
            store,
            sups_of,
            meta_cache: std::collections::HashMap::new(),
            superseded_cache: std::collections::HashMap::new(),
        }))
    }

    fn meta(&mut self, rev: &str) -> Result<Option<RevisionMeta>, StoreError> {
        if let Some(m) = self.meta_cache.get(rev) {
            return Ok(m.clone());
        }
        let m = revision_meta_one(self.store, rev)?;
        self.meta_cache.insert(rev.to_string(), m.clone());
        Ok(m)
    }

    fn superseded_in_view(&mut self, rev: &str, view_key: &[String], projects: &[String]) -> Result<bool, StoreError> {
        let key = (rev.to_string(), view_key.to_vec());
        if let Some(v) = self.superseded_cache.get(&key) {
            return Ok(*v);
        }
        let v = is_superseded_unscoped(self.store, rev, projects)?;
        self.superseded_cache.insert(key, v);
        Ok(v)
    }

    /// Least-fixed-point grounded set over the explored closure, restricted
    /// to nodes surviving in the given view — delegating to the ONE shared
    /// `compute_grounded_set` implementation (G5) so whole-store reads and
    /// targeted citation opens can never diverge in support semantics.
    fn grounded_in_view(&mut self, projects: &[String]) -> Result<std::collections::HashSet<String>, StoreError> {
        // Injective view key (G9): the sorted+deduplicated project sequence
        // itself, never a joined string — no delimiter collision can alias
        // two distinct caller views onto one cached supersession decision.
        let mut view_key = projects.to_vec();
        view_key.sort();
        view_key.dedup();
        // Per-node base membership: live, visible in the view, and not
        // superseded in the view. Temporal admission is trivially true at
        // as_of = None — the only horizon citation opens ever evaluate.
        let mut base: std::collections::HashSet<String> = std::collections::HashSet::new();
        let nodes: Vec<String> = self.sups_of.keys().cloned().collect();
        for node in &nodes {
            let Some(meta) = self.meta(node)? else { continue };
            if !visible_to(self.store, &meta, projects)? {
                continue;
            }
            if self.superseded_in_view(node, &view_key, projects)? {
                continue;
            }
            base.insert(node.clone());
        }
        Ok(compute_grounded_set(&base, &self.sups_of))
    }
}

pub(crate) fn temporal_ok(meta: &RevisionMeta, as_of: &str) -> bool {
    // Date-only effective bounds denote whole calendar days. Fact grounding can
    // legitimately evaluate a datetime inside such a day; a plain lexicographic
    // comparison would treat "2026-01-01T12:00:00Z" as after the date-only
    // inclusive bound "2026-01-01".
    let same_day_date_bound = |bound: &str, moment: &str| {
        bound.len() == 10 && moment.len() > 10 && moment.starts_with(bound)
    };
    if let Some(f) = &meta.effective_from {
        if !f.is_empty() && f.as_str() > as_of && !same_day_date_bound(f, as_of) {
            return false;
        }
    }
    if let Some(u) = &meta.effective_until {
        if !u.is_empty() && u.as_str() < as_of && !same_day_date_bound(u, as_of) {
            return false;
        }
    }
    true
}


/// Whether revision `s` actively supersedes revision `r` for a query about
/// scope `query_scope` (empty = unscoped/broad query). A scoped correction
/// retires its predecessor only inside its own scope for scoped reads; a
/// global correction (empty scope) retires it everywhere. Phase-1 semantics:
/// broad unscoped reads apply only global supersessions.
pub(crate) fn supersedes_in_scope(s: &RevisionMeta, query_scope: &str) -> bool {
    supersedes_in_scope_parts(&s.supersede_mode, &s.scope, query_scope)
}

/// Field-level form of the supersession scope rule — the linear chain walk
/// (G6) tests links without ever materializing a `RevisionMeta`.
/// Full supersession (explicit mode or a global scope-less correction)
/// retires the predecessor in every scope. A partial scoped correction
/// retires it only inside the correction's own scope for scoped reads,
/// and never for broad unscoped reads (phase-1 semantics).
pub(crate) fn supersedes_in_scope_parts(supersede_mode: &str, scope: &str, query_scope: &str) -> bool {
    if supersede_mode == "full" || scope.is_empty() {
        return true;
    }
    !query_scope.is_empty() && scope.eq_ignore_ascii_case(query_scope)
}


/// Compute the eligible revision set for one read: visible to the caller,
/// inside its effective window at `as_of`, not superseded by an eligible
/// successor in scope, and — for multi-source claims — still backed by at
/// least one visible support. Computed at read time, so import order and
/// late arrivals can never revive a superseded revision.
pub fn eligible_revisions(store: &Store, projects: &[String], as_of: &str, query_scope: &str) -> Result<std::collections::HashMap<String, RevisionMeta>, StoreError> {
    let mut sorted = projects.to_vec();
    sorted.sort();
    sorted.dedup();
    let (gen, dv) = store.storage_version_token();
    let key = (gen, dv, sorted, as_of.to_string(), query_scope.to_string());
    if let Some((_, cached)) = store.eligibility_cache.borrow().iter().find(|(k, _)| *k == key) {
        return Ok(cached.clone());
    }
    let computed = eligible_revisions_inner(store, projects, Some(as_of), query_scope)?;
    let mut cache = store.eligibility_cache.borrow_mut();
    cache.retain(|(k, _)| k.0 == key.0 && k.1 == key.1);
    cache.push((key, computed.clone()));
    if cache.len() > 16 { cache.remove(0); }
    Ok(computed)
}


/// Full eligibility analysis for one read horizon: the eligible set plus the
/// scope-aware superseded set and the grounded-support set. Citation opens
/// reuse this so reads and citations share ONE support-validity decision —
/// and so the `superseded` citation marker means actual supersession rather
/// than ineligibility-for-any-reason.
type EligibilityTuple = (std::collections::HashMap<String, RevisionMeta>, std::collections::HashSet<String>, std::collections::HashSet<String>, std::collections::HashSet<String>);

pub struct EligibilityAnalysis {
    pub eligible: std::collections::HashMap<String, RevisionMeta>,
    pub superseded: std::collections::HashSet<String>,
    pub grounded: std::collections::HashSet<String>,
    /// Tier-2 publication revisions whose support validated through
    /// home-project grounding rather than reader-relative grounding.
    /// Citation support-validation keys on membership here — never on the
    /// private support revisions themselves, which stay invisible.
    pub tier2_home_supported: std::collections::HashSet<String>,
}


pub fn eligibility_analysis(store: &Store, projects: &[String], as_of: Option<&str>, query_scope: &str) -> Result<EligibilityAnalysis, StoreError> {
    let (eligible, superseded, grounded, tier2_home_supported) = eligibility_compute(store, projects, as_of, query_scope)?;
    Ok(EligibilityAnalysis { eligible, superseded, grounded, tier2_home_supported })
}


/// `as_of` of `None` skips the temporal window checks entirely (citation
/// opens): visibility, revocation, supersession and support still apply.
pub(crate) fn eligible_revisions_inner(store: &Store, projects: &[String], as_of: Option<&str>, query_scope: &str) -> Result<std::collections::HashMap<String, RevisionMeta>, StoreError> {
    Ok(eligibility_compute(store, projects, as_of, query_scope)?.0)
}


/// The ONE support-grounding fixed point (G5): least fixed point over
/// reverse dependency edges, shared verbatim by whole-store eligibility and
/// targeted citation evaluation so the two paths can never diverge.
/// Grounded means: no support links, or at least one non-self support that
/// is itself grounded. Seeds are base members with no/empty links;
/// propagation follows reverse dependents; cycles (including self-loops)
/// never enter the set — fail-closed by construction. `support_links` may
/// carry entries for nodes outside `base`; they simply never seed nor
/// propagate, exactly matching both callers' semantics.
fn compute_grounded_set(
    base: &std::collections::HashSet<String>,
    support_links: &std::collections::HashMap<String, Vec<String>>,
) -> std::collections::HashSet<String> {
    let mut grounded: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dependents: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    let mut worklist: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    for rev in base {
        match support_links.get(rev) {
            None => {
                grounded.insert(rev.clone());
                worklist.push_back(rev.clone());
            }
            Some(sups) if sups.is_empty() => {
                grounded.insert(rev.clone());
                worklist.push_back(rev.clone());
            }
            Some(sups) => {
                for sup in sups {
                    if *sup != *rev {
                        dependents.entry(sup.clone()).or_default().push(rev.clone());
                    }
                }
            }
        }
    }
    while let Some(rev) = worklist.pop_front() {
        if let Some(deps) = dependents.get(&rev) {
            for dep in deps.clone() {
                if grounded.contains(&dep) {
                    continue;
                }
                let ok = match support_links.get(&dep) {
                    Some(sups) => sups.iter().any(|sup| *sup != dep && grounded.contains(sup)),
                    _ => true,
                };
                if ok {
                    grounded.insert(dep.clone());
                    worklist.push_back(dep);
                }
            }
        }
    }
    grounded
}

/// Linear-time supersession resolution (G6): the exact chain semantics of
/// the legacy per-head walk — per-link scope testing, tombstone-bridged
/// linkage, cycles, self-loops — at strictly O(V) edge examinations across
/// the whole read, replacing the O(V^2) shape where every visible head
/// re-expanded its full transitive suffix.
///
/// The functional-graph invariant that licenses the global gate: every
/// revision supersedes AT MOST one target (out-degree <= 1), so the forward
/// closure of any node is a simple path, not a tree. Whenever a node first
/// enters `superseded`, the walk that inserted it immediately continues
/// through that node's outgoing edge — expanding its entire valid suffix
/// until the chain ends, a link fails the scope test (a wall every later
/// walk would hit identically), or the walk re-encounters a node already
/// on its own path (which, the path being simple, means the cycle's full
/// membership is already expanded). Consequently a node already in
/// `superseded` can never lead to undiscovered targets, and terminating
/// the walk there is exact — on chains, branches, partial scopes, revoked
/// or deleted intermediates, self-loops, lassos and cycles alike.
///
/// Zero `RevisionMeta` materialization: link lookups read
/// `(supersedes, supersede_mode, scope)` borrows straight out of the index
/// maps. Returns the superseded set plus the deterministic count of edge
/// examinations, so tests can assert the linear bound without timing
/// flakiness.
pub(crate) fn compute_superseded_set<'a>(
    heads: impl IntoIterator<Item = &'a RevisionMeta>,
    meta_index: &std::collections::HashMap<&str, &'a RevisionMeta>,
    tombstone_links: &std::collections::HashMap<String, (String, String, String)>,
    query_scope: &str,
) -> (std::collections::HashSet<String>, usize) {
    let link_of = |rev: &str| -> Option<(Option<&str>, &str, &str)> {
        if let Some(m) = meta_index.get(rev) {
            return Some((m.supersedes.as_deref(), m.supersede_mode.as_str(), m.scope.as_str()));
        }
        tombstone_links.get(rev).map(|(target, mode, scope)| {
            (if target.is_empty() { None } else { Some(target.as_str()) }, mode.as_str(), scope.as_str())
        })
    };
    let mut superseded: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut steps = 0usize;
    for s in heads {
        // The chain head is always a live visible revision; intermediates
        // propagate linkage whether or not they are themselves visible or
        // even live (tombstones carry the walk across deletions), exactly
        // as before — revocation of an intermediate must not resurrect its
        // ancestors because the head still asserts replacement of the line.
        let mut author = s.revision.as_str();
        while let Some((supersedes, mode, scope)) = link_of(author) {
            let Some(target) = supersedes else { break };
            steps += 1;
            if !supersedes_in_scope_parts(mode, scope, query_scope) {
                break;
            }
            if !superseded.insert(target.to_string()) {
                break;
            }
            author = target;
        }
    }
    (superseded, steps)
}

pub(crate) fn eligibility_compute(store: &Store, projects: &[String], as_of: Option<&str>, query_scope: &str) -> Result<EligibilityTuple, StoreError> {
    eligibility_compute_depth(store, projects, as_of, query_scope, 0)
}


/// Depth guard: tier-2 home-grounding nests one home-project analysis per
/// distinct home project. The nested evaluation IS the home-relative view, so
/// it must not nest again — depth 1 uses reader-relative grounding only, which
/// in home context is the same thing. One level suffices because tier-2 write
/// guards require direct supports to be tier-1 revisions.
pub(crate) fn eligibility_compute_depth(store: &Store, projects: &[String], as_of: Option<&str>, query_scope: &str, depth: usize) -> Result<EligibilityTuple, StoreError> {
    let temporal = |m: &RevisionMeta| as_of.is_none_or(|a| temporal_ok(m, a));
    let all = all_revision_meta(store)?;
    // Bulk-loaded revocations (issue #228): one scan per eligibility
    // computation instead of two SQL round-trips per revision. A load failure
    // fails CLOSED as Err — proceeding under assumed zero revocations would
    // silently un-revoke every restricted revision.
    let revocations = load_revocations(store)?;
    // O(1) revision lookup for the supersession chain walk; revisions are
    // primary-keyed unique, so the index cannot diverge from the scan.
    let meta_index: std::collections::HashMap<&str, &RevisionMeta> =
        all.iter().map(|m| (m.revision.as_str(), m)).collect();
    // Visible+temporal set computed ONCE: the pre-fix code scanned `all` twice
    // (once for the scope-filtered base, once for the identical unfiltered
    // set), doubling the per-revision revocation cost it was already paying.
    let unfiltered: std::collections::HashMap<String, RevisionMeta> = {
        let mut u = std::collections::HashMap::new();
        for m in &all {
            if visible_to_with_revocations(m, projects, &revocations) && temporal(m) {
                u.insert(m.revision.clone(), m.clone());
            }
        }
        u
    };
    // Supersession is computed over the scope-UNFILTERED base: a narrowing
    // correction (full supersession with narrowed scope) retracts its
    // predecessor everywhere even though the successor itself serves only
    // its own scope. Scope visibility filtering happens after supersession.
    let mut base = unfiltered.clone();
    if !query_scope.is_empty() {
        base.retain(|_, m| m.scope.is_empty() || m.scope.eq_ignore_ascii_case(query_scope));
    }
    // Supersession pass, transitive and chain-aware with PER-LINK scope
    // testing: walk the supersedes chain backward, but crossing each link
    // requires THAT link's supersession to apply in the query scope — tested
    // against the link-authoring revision's own mode and scope. A partial
    // correction only ever replaced its predecessor inside its own scope, so
    // for out-of-scope reads the walk stops at that boundary: with
    // r1(broad) <- r2(partial,staging) <- r3(full,staging), a production
    // query keeps r1 — no revision in the chain ever governed production
    // content. Full/full/full chains propagate everywhere, so revoking an
    // intermediate correction still cannot resurrect the original. Linkage
    // comes from the revisions table (not the eligible set), so revoked or
    // invisible intermediates still propagate their chain semantics. Cycle
    // protection via the global gate on the functional graph.
    // Chain linkage draws on live revisions UNION deletion tombstones: a
    // purged intermediate's linkage survives content deletion so chains
    // cannot silently resurrect originals. Tombstone rows never become
    // visible or eligible — they only carry the walk across the gap.
    let tombstone_links: std::collections::HashMap<String, (String, String, String)> = {
        let mut map = std::collections::HashMap::new();
        let mut stmt = store.conn.prepare("SELECT revision, supersedes, supersede_mode, scope FROM revision_tombstones")?;
        let rows = stmt.query_map(params![], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
        })?;
        for r in rows {
            let r = r?;
            if !r.1.is_empty() {
                map.insert(r.0.clone(), (r.1, r.2, r.3));
            }
        }
        map
    };
    // Linear walk (G6): the shared `compute_superseded_set` helper — see its
    // documentation for the functional-graph invariant licensing the global
    // gate. Semantics are identical to the legacy per-head walk; the step
    // count is observability for tests.
    let (superseded, _walk_steps) = compute_superseded_set(unfiltered.values(), &meta_index, &tombstone_links, query_scope);
    for rev in &superseded {
        base.remove(rev);
    }
    // Multi-source support pass, fail-closed with fixed-point cascade: a
    // claim revision with support links stays only while at least one support
    // itself survives in the eligible set — visible, temporally valid, inside
    // the read scope, and neither superseded nor support-invalidated. Because
    // claims can themselves support other claims, removal iterates to a fixed
    // point so chains (sup1 -> claimA -> claimB) cascade cleanly. A support
    // superseded only inside one scope still counts outside that scope,
    // because the superseded set above is already scope-aware.
    let support_links: std::collections::HashMap<String, Vec<String>> = {
        let mut map: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
        let mut stmt = store
            .conn
            .prepare("SELECT claim_revision, support_revision FROM supports")?;
        let rows = stmt.query_map(params![], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for pair in rows {
            let pair = pair?;
            map.entry(pair.0).or_default().push(pair.1);
        }
        map
    };
    // Grounded support: "independent" support must actually bottom out in
    // evidence that stands on its own. A revision is grounded when it has no
    // support links or at least one support that is itself grounded; support
    // cycles (including self-support) never enter the grounded set, so a
    // claim leaning only on cyclic support fails closed. Computed as a
    // forward fixed point over the surviving base.
    // Worklist algorithm over reverse dependency edges (PR #229 review
    // round 6): the naive fixed point re-scans every revision per pass, so
    // a linear dependent-support chain in adverse hash order grounded one
    // revision per pass — O(N²). Reverse edges make each grounding propagate
    // directly to its dependents: every edge is examined at most once,
    // O(V + E). Semantics are unchanged: grounded means no support links or
    // at least one support itself grounded; cycles never enter the set.
    let base_keys: std::collections::HashSet<String> = base.keys().cloned().collect();
    let grounded = compute_grounded_set(&base_keys, &support_links);
    // Tier-2 cross-project publication grounding. A published lesson lives in
    // its home project with an audience grant; its tier-1 backing evidence
    // deliberately stays private to the home project — the recipient never
    // sees the evidence, its title or its existence. Reader-relative
    // grounding would therefore invalidate every cross-project publication
    // for exactly the recipients it was published to. Instead, tier-2 records
    // ground in their HOME project context: the publication survives while
    // its backing support remains valid (visible, unrevoked, un-superseded,
    // undeleted) in the home project, and disappears everywhere — including
    // for the home reader — the moment that backing fails, because the
    // publication's evidential basis is gone. Ordinary (non-tier-2) revisions
    // keep strictly reader-relative grounding: M2 lifecycle semantics are
    // unchanged because tier2_meta is empty for every pre-M3 store.
    let tier2_home: std::collections::HashMap<String, String> = {
        let mut map = std::collections::HashMap::new();
        if depth == 0 {
            let mut stmt = store.conn.prepare(
                "SELECT t.revision, r.project FROM tier2_meta t JOIN revisions r ON t.revision = r.revision"
            )?;
            let rows = stmt.query_map(params![], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (rev, proj) = row?;
                map.insert(rev, proj);
            }
        }
        map
    };
    // Home-grounded support sets per distinct home project, computed lazily
    // and only when a support-linked tier-2 record is even present in base.
    let mut home_grounded: std::collections::HashMap<String, std::collections::HashSet<String>> = std::collections::HashMap::new();
    if depth == 0 {
        // Homes are needed for every visible+temporal tier-2 revision with
        // support links — INCLUDING superseded ones. A recipient must be
        // able to open the historical citation to a superseded publication
        // (marked superseded) exactly while its backing evidence remains
        // valid in the home project; dropping superseded revisions here
        // would kill those citations outright.
        let homes_needed: std::collections::HashSet<String> = unfiltered
            .keys()
            .filter(|rev| tier2_home.contains_key(*rev))
            .filter(|rev| support_links.get(*rev).is_some_and(|s| !s.is_empty()))
            .map(|rev| tier2_home[rev].clone())
            .collect();
        for home in homes_needed {
            let home_projects = vec![home.clone()];
            let (_, _, hg, _) = eligibility_compute_depth(store, &home_projects, as_of, query_scope, 1)?;
            home_grounded.insert(home, hg);
        }
    }
    let mut tier2_home_supported: std::collections::HashSet<String> = std::collections::HashSet::new();
    base.retain(|rev, _| {
        match support_links.get(rev) {
            Some(sups) if !sups.is_empty() => {
                if sups.iter().any(|sup| grounded.contains(sup)) {
                    return true;
                }
                // Home-project grounding for tier-2 publications only.
                match tier2_home.get(rev) {
                    Some(home) => match home_grounded.get(home) {
                        Some(hg) => {
                            let ok = sups.iter().any(|sup| hg.contains(sup));
                            if ok {
                                tier2_home_supported.insert(rev.clone());
                            }
                            ok
                        }
                        None => false,
                    },
                    None => false,
                }
            }
            _ => true,
        }
    });
    // Superseded tier-2 publications never reached the retain loop above
    // (superseded revisions leave base before support validation), but their
    // historical citations must keep resolving while their backing evidence
    // remains valid in the home project. Validate them against the same
    // reader-relative-or-home-grounded support rule; revoked, deleted and
    // unsupported ones fail here exactly as live revisions do.
    if depth == 0 {
        for rev in unfiltered.keys() {
            if base.contains_key(rev) || !tier2_home.contains_key(rev) {
                continue;
            }
            let sups = match support_links.get(rev) {
                Some(s) if !s.is_empty() => s,
                _ => continue,
            };
            if sups.iter().any(|sup| grounded.contains(sup)) {
                tier2_home_supported.insert(rev.clone());
                continue;
            }
            if let Some(home) = tier2_home.get(rev) {
                if let Some(hg) = home_grounded.get(home) {
                    if sups.iter().any(|sup| hg.contains(sup)) {
                        tier2_home_supported.insert(rev.clone());
                    }
                }
            }
        }
    }
    // Grounded stays strictly reader-relative. Home-grounded private support
    // revisions are NOT unioned in: the union would let an unrelated revoked
    // non-tier-2 claim in the home project pass citation support-validation
    // for the recipient — a confused-deputy leak through the support graph.
    // Tier-2 publications validated via home-grounding are returned as their
    // own set; citation support-validation keys on the tier-2 revision's
    // membership in exactly that set, never on the private support's.
    Ok((base, superseded, grounded, tier2_home_supported))
}


/// Supersession links from FULL revision metadata: live rows union deletion
/// tombstones. Lineage is pure ancestry — scope, liveness, revocation and
/// visibility are irrelevant to it. Conflict detection keys on this because
/// the retrieval pool is truncated and often lacks the intermediate links
/// needed to prove ancestry.
pub(crate) fn supersession_links(store: &Store) -> Result<std::collections::HashMap<String, String>, StoreError> {
    load_supersession_parents(store)
}

/// The immediate supersession parent map — child revision → the revision it
/// supersedes — from live revisions UNION deletion tombstones, loaded in one
/// O(V) pass. Live rows win where both exist; tombstones fill the gaps
/// deletion left. Shared by every ancestor-resolution consumer so no caller
/// ever re-derives linkage inconsistently.
pub(crate) fn load_supersession_parents(store: &Store) -> Result<std::collections::HashMap<String, String>, StoreError> {
    // Two direct two-column scans — the full metadata projection of
    // `all_revision_meta` (audience joins, temporal fields, authorship) is
    // pure waste for a linkage-only consumer, and the scan counter must stay
    // zero so citation/ancestry paths never secretly regress to whole-store
    // metadata loads.
    let mut links: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    {
        let mut stmt = store
            .conn
            .prepare("SELECT revision, supersedes FROM revisions WHERE supersedes IS NOT NULL AND supersedes != ''")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        for row in rows {
            let (rev, target) = row?;
            links.insert(rev, target);
        }
    }
    let mut stmt = store
        .conn
        .prepare("SELECT revision, supersedes FROM revision_tombstones WHERE supersedes IS NOT NULL AND supersedes != ''")?;
    let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    for row in rows {
        let (rev, target) = row?;
        // Live rows win where both exist — the live row is the
        // authority — but tombstones fill the gaps deletion left.
        links.entry(rev).or_insert(target);
    }
    Ok(links)
}


/// Chain lineage: map every known revision to the set of ALL its transitive
/// supersession ancestors, walking live revisions UNION deletion tombstones
/// with cycle protection. True lineal ancestry — not root-only grouping —
/// because correction histories can BRANCH: two independent corrections of
/// one revision share an ancestor yet neither descends from the other, and
/// they may assert incompatible positions. Root-collapse would treat them as
/// one position and suppress exactly the unresolved dispute conflict
/// detection exists to expose; pairwise ancestry keeps branches conflicting
/// while linear chains (one member descending from the other, even through
/// ineligible or purged intermediates) never do.
pub fn chain_ancestors(store: &Store) -> Result<std::collections::HashMap<String, std::collections::HashSet<String>>, StoreError> {
    let links = load_supersession_parents(store)?;
    let starts: Vec<&str> = links.keys().map(|s| s.as_str()).collect();
    Ok(resolve_ancestors_for(&links, starts))
}

/// On-demand ancestor resolution: the parent map still loads once in O(V),
/// but transitive ancestor sets are materialized ONLY for the deduplicated
/// requested revisions — never for every revision in the store. Search
/// inspects ancestry solely for its handful of hydrated candidates and the
/// brief solely for lessons in multi-member claim groups, so full-store
/// materialization was quadratic waste (every chain node resolved against
/// every other) on correction-heavy corpora. Walk semantics — direction,
/// branching, tombstone traversal and cycle protection — are identical to
/// `chain_ancestors`; the result is exactly that function's output
/// restricted to the requested revisions.
pub fn chain_ancestors_for<'a, I>(store: &Store, revisions: I) -> Result<std::collections::HashMap<String, std::collections::HashSet<String>>, StoreError>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut dedup: Vec<&str> = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for rev in revisions {
        if seen.insert(rev) {
            dedup.push(rev);
        }
    }
    if dedup.is_empty() {
        // No candidates — zero SQLite work at all.
        return Ok(std::collections::HashMap::new());
    }
    let links = load_supersession_parents(store)?;
    Ok(resolve_ancestors_for(&links, dedup))
}

fn resolve_ancestors_for(
    links: &std::collections::HashMap<String, String>,
    starts: Vec<&str>,
) -> std::collections::HashMap<String, std::collections::HashSet<String>> {
    let mut out: std::collections::HashMap<String, std::collections::HashSet<String>> = std::collections::HashMap::new();
    for start in starts {
        // Walk the supersedes chain, collecting every reachable ancestor.
        // The visited set doubles as cycle protection: a cyclic link ends
        // the walk instead of looping. Chains in correction histories are
        // short, so an unmemoized walk per revision is cheap and — more
        // importantly — obviously correct. Revisions without a parent link
        // carry no entry at all — exactly as in the full-store resolution.
        if !links.contains_key(start) {
            continue;
        }
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut cur = start.to_string();
        while let Some(next) = links.get(&cur).cloned() {
            if !seen.insert(next.clone()) {
                break;
            }
            cur = next;
        }
        out.insert(start.to_string(), seen);
    }
    out
}

impl Store {
    /// Resolve a citation token using the caller's already-resolved project
    /// list. This is the authorization-canonical form: project identity is a
    /// sequence everywhere, never a comma-joined encoding.
    pub fn open_citation_for_projects(&self, token: &str, projects: &[String]) -> Result<Option<CitationOpen>, StoreError> {
        let row = match self.conn.query_row(
            "SELECT p.id, p.revision, p.section, p.text, r.article_id,
                    s.title, s.publisher, s.url, COALESCE(NULLIF(r.revision_url, ''), s.revision_url), s.license
             FROM citations c
             JOIN passages p ON c.passage_id = p.id
             JOIN revisions r ON p.revision = r.revision
             JOIN sources s ON r.article_id = s.article_id
             WHERE c.token = ?1",
            params![token],
            |row| {
                Ok((
                    row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?, row.get::<_, String>(4)?, row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?, row.get::<_, String>(7)?, row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                ))
            },
        ) {
            Ok(row) => Some(row),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e.into()),
        };
        let Some((pid, revision, section, text, article_id, title, publisher, url, revision_url, license)) = row else {
            return Ok(None);
        };
        let meta_one = revision_meta_one(self, &revision)?;
        let superseded_marker;
        if let Some(meta) = meta_one.as_ref() {
            if !visible_to(self, meta, projects)? {
                return Ok(None);
            }
            // Citation eligibility uses no temporal horizon: a citation is the
            // immutable audit record of what was shown while the revision was
            // served. Blocking conditions are permission/revocation (above) and
            // support failure — evaluated with the SAME grounded-support
            // decision reads use, so a citation never resolves for a claim
            // (self-supported, cyclic, or support-invalidated) that could
            // never serve in any read. Supersession of the cited revision
            // itself NEVER blocks: corrections retire the current view, not
            // the historical evidence, per the roadmap's immutable-revision
            // contract. Such citations resolve with the historical marker —
            // and the marker means ACTUAL supersession, not ineligibility
            // for any other reason.
            let mut stmt = self
                .conn
                .prepare("SELECT support_revision FROM supports WHERE claim_revision = ?1")?;
            let rows = stmt.query_map(params![revision], |row| row.get::<_, String>(0))?;
            let links = rows.collect::<Result<Vec<String>, _>>()?;
            // Support validation shares the read path's ONE decision: a
            // support link is valid when reader-relative grounded, exactly
            // as in search and briefs. Tier-2 publications additionally
            // validate when the publication itself is home-grounded — keyed
            // on the publication's tier-2 status, so no private home-project
            // revision ever becomes citation-validating support for an
            // unrelated claim (the confused-deputy shape the old unioned
            // grounded set permitted). Evaluated TARGETED (F9): only the
            // support subgraph reachable from this citation's links is
            // explored — groundedness is a closure-local property, so the
            // restricted least fixed point is bit-identical to the full-store
            // analysis for these nodes — and the zero-link fast path runs no
            // support queries at all. Self-loops and cycles never ground
            // (same seed/propagation rules), revoked/superseded supports fail
            // closed, and tier-2 home grounding re-evaluates the same
            // closure from the home project's view at depth-1 semantics.
            // Marker parity (F9): given visibility and support validity, the
            // full analysis's eligible set contains this revision iff it is
            // not superseded, and the superseded set is the exact complement
            // on that axis — so both arms below can key the marker directly
            // on the supersession decision with no residual neither-case.
            if links.is_empty() {
                // Zero-link fast path: no support evaluation at all.
                superseded_marker = is_superseded_unscoped(self, &revision, projects)?;
            } else if let Some(mut eval) = TargetedSupportEval::explore(self, &links)? {
                // Small closure (<= TARGETED_SUPPORT_MAX_NODES): strictly
                // targeted — zero whole-store scans.
                let reader_grounded = eval.grounded_in_view(projects)?;
                let targeted_valid = if links.iter().any(|sup| reader_grounded.contains(sup)) {
                    true
                } else if crate::store::is_tier2(self, &revision)? {
                    // Home-project grounding, mirroring the depth-1 nested
                    // analysis: the home IS the publication's own project
                    // (tier2_home joins tier2_meta against the revision row).
                    let home_projects = vec![meta.project.clone()];
                    let home_grounded = eval.grounded_in_view(&home_projects)?;
                    links.iter().any(|sup| home_grounded.contains(sup))
                } else {
                    false
                };
                if !targeted_valid {
                    return Ok(None);
                }
                superseded_marker = is_superseded_unscoped(self, &revision, projects)?;
            } else {
                // Large closure: per-node targeted SQL loses to the bulk
                // analysis past the crossover, so fall back to the reference
                // algorithm wholesale — bit-identical by construction.
                let analysis = eligibility_analysis(self, projects, None, "")?;
                let tier2_backed = analysis.tier2_home_supported.contains(&revision)
                    && crate::store::is_tier2(self, &revision)?;
                let support_valid = links.iter().any(|sup| analysis.grounded.contains(sup))
                    || tier2_backed;
                if !support_valid {
                    return Ok(None);
                }
                superseded_marker = analysis.superseded.contains(&revision);
            }
        } else {
            // The citation join already proved the revision row exists. A
            // successful metadata scan that omits it is internally inconsistent;
            // withhold rather than falling back to public access.
            return Ok(None);
        }
        Ok(Some(CitationOpen {
            citation: token.to_string(),
            passage_id: pid,
            revision,
            article_id: article_id.clone(),
            section,
            text,
            source: SourceInfo { article_id, title, publisher, url, revision_url, license },
            superseded: superseded_marker,
        }))
    }

    /// Compatibility wrapper for older core callers that still carry the
    /// comma-joined caller encoding. New callers must use
    /// `open_citation_for_projects` so project identity remains a sequence.
    pub fn open_citation(&self, token: &str, caller: &str) -> Result<Option<CitationOpen>, StoreError> {
        let projects: Vec<String> = caller.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        let projects = if projects.is_empty() { vec!["public".to_string()] } else { projects };
        self.open_citation_for_projects(token, &projects)
    }
}
