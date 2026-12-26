//! Bounded, deterministic fact-dependency edges (`depends_on`, `corrects`,
//! `contradicts`, `related_to`) and their zero-LLM read-time evaluation.
//!
//! Edges are durable project-scoped records; their EFFECT on beliefs is
//! derived at read time from the same assertion-projection inputs as truth
//! maintenance, never stored as mutable fact state. An edge carrying a
//! `revision` is valid only while that revision is caller-eligible and
//! non-revoked, so revoking the establishing evidence withdraws the edge
//! exactly like withdrawing support withdraws an assertion.
//!
//! Conflicted-premise policy: a `conflicted` belief — temporally conflicted
//! in its singleton slot at the read's as_of, or marked conflicted through
//! an active `contradicts` edge / effective mutual-correction cycle — is
//! UNSETTLED truth, never an established premise. Any dependent whose
//! `depends_on` premise chain reaches a conflicted belief degrades to
//! `needs_recheck` (fail-closed), while the conflicted belief itself keeps
//! its `"conflicted"` status unless its own dependencies independently
//! fail. When the conflict resolves in the premise's favor (the
//! contradicting side is retracted or revoked, or the slot cleanly
//! supersedes back), dependents recover to `active` in the same read
//! pipeline. A temporally conflicted fact likewise cannot suppress another
//! fact through `corrects` — circular or unsettled priority is a conflict
//! surface, never a supersession authority.

use rusqlite::params;
use std::collections::{HashMap, HashSet, VecDeque};

use crate::store::{Store, StoreError};
use crate::types::now_rfc3339;

use super::truth::EdgeKind;
use super::{invalid_fact, invalid_fact_notfound, FactRow};

pub const EDGE_TYPES: [&str; 4] = ["depends_on", "corrects", "contradicts", "related_to"];

/// Maximum dependency-chain depth evaluated transitively. Beyond this depth a
/// premise is treated as unverifiable (fail-closed), so cyclic or runaway
/// graphs always terminate deterministically.
pub(crate) const MAX_EDGE_DEPTH: usize = 8;
/// Maximum number of distinct nodes one evaluation may visit.
pub(crate) const MAX_EDGE_VISITED: usize = 256;

/// The exact per-fact reason a fact degraded to `needs_recheck`. Aggregate
/// read completeness is a property of the whole read; this is a property of
/// ONE fact — an unrelated over-budget chain sharing a logical slot can
/// never rewrite another fact's cause. Precedence when several causes hit
/// the same fact: NonConvergent > BreadthExceeded > DepthExceeded > Premise.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub(crate) enum RecheckCause {
    /// Lowest precedence: a premise is genuinely unavailable, dead,
    /// conflicted, or unrestorable — truth-shaped failure, not truncation.
    Premise,
    /// The fact's own dependency subgraph exceeded the depth budget, or the
    /// truncation unloading one of its premises was depth-driven.
    DepthExceeded,
    /// Breadth analog of the above.
    BreadthExceeded,
    /// The bounded correction/contradiction fixpoint halted on oscillation
    /// involving this fact (or its active corrector).
    NonConvergent,
}

impl RecheckCause {
    /// Precedence merge: keep the higher-priority cause.
    pub(crate) fn merge(self, other: RecheckCause) -> RecheckCause {
        self.max(other)
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            RecheckCause::Premise => "needs_recheck_premise",
            RecheckCause::DepthExceeded => "needs_recheck_depth",
            RecheckCause::BreadthExceeded => "needs_recheck_breadth",
            RecheckCause::NonConvergent => "needs_recheck_non_convergent",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FactEdgeSpec {
    pub project: String,
    /// Dependent (for `depends_on`) or source endpoint of the edge.
    pub from_fact_id: String,
    /// Premise (for `depends_on`) or target endpoint of the edge.
    pub to_fact_id: String,
    /// depends_on | corrects | contradicts | related_to
    pub edge_type: String,
    /// Optional establishing revision; revoking it invalidates the edge.
    #[serde(default)]
    pub revision: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct FactEdgeReceipt {
    pub status: String,
    pub edge_id: String,
    pub project: String,
    pub from_fact_id: String,
    pub to_fact_id: String,
    pub edge_type: String,
}

#[derive(Debug, Clone)]
pub(crate) struct FactEdgeRow {
    from_scope: String,
    to_scope: String,
    pub edge_id: String,
    pub project: String,
    pub from_fact_id: String,
    pub to_fact_id: String,
    pub edge_type: String,
    pub revision: String,
}

pub(crate) fn edge_id_for(project: &str, from: &str, to: &str, edge_type: &str) -> String {
    // FROZEN v1 wire/storage format salt — must remain byte-identical forever.
    let input = format!("ganesh-fact-edge-v1|{project}|{from}|{to}|{edge_type}");
    format!("edge-{}", &crate::citation::sha256_hex(input.as_bytes())[..24])
}

fn fact_project_conn(conn: &rusqlite::Connection, fact_id: &str) -> Result<Option<String>, StoreError> {
    match conn.query_row("SELECT project FROM facts WHERE fact_id = ?1", params![fact_id], |r| r.get(0)) {
        Ok(project) => Ok(Some(project)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn revision_exists_conn(conn: &rusqlite::Connection, revision: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM revisions WHERE revision = ?1)", params![revision], |r| r.get::<_, bool>(0))?)
}

/// Owner-only write boundary for one durable edge. Both endpoints must exist
/// inside the edge's project: cross-project edges are rejected because they
/// would leak existence or state across the credential boundary, and memory
/// truth is project-local. Self-loops and unknown edge types are malformed.
/// The optional establishing revision must exist when provided.
pub fn upsert_fact_edge(store: &mut Store, spec: &FactEdgeSpec) -> Result<FactEdgeReceipt, StoreError> {
    let tx = store.conn.transaction()?;
    let receipt = upsert_fact_edge_tx(&tx, spec)?;
    tx.commit()?;
    // Idempotent edge replays are no-ops over durable state: they must not
    // invalidate read caches.
    if receipt.status == "inserted" {
        store.note_content_mutation();
    }
    Ok(receipt)
}

/// Transaction-aware edge upsert: validation and insertion land inside the
/// CALLER's transaction so composite write paths (belief feedback writing a
/// fact, its lineage edge and the audit event) commit atomically or roll
/// back completely.
pub(crate) fn upsert_fact_edge_tx(tx: &rusqlite::Connection, spec: &FactEdgeSpec) -> Result<FactEdgeReceipt, StoreError> {
    if !EDGE_TYPES.contains(&spec.edge_type.as_str()) {
        return Err(invalid_fact(format!(
            "invalid edge_type {:?}: expected one of {}",
            spec.edge_type,
            EDGE_TYPES.join(", ")
        )));
    }
    if spec.from_fact_id == spec.to_fact_id {
        return Err(invalid_fact("self-loop edge: from_fact_id and to_fact_id must differ"));
    }
    for endpoint in [&spec.from_fact_id, &spec.to_fact_id] {
        match fact_project_conn(tx, endpoint)? {
            None => return Err(invalid_fact_notfound(format!("fact {endpoint} does not exist in project {:?}", spec.project))),
            Some(project) if project != spec.project => {
                return Err(invalid_fact_notfound(format!("fact {endpoint} does not exist in project {:?}", spec.project)));
            }
            Some(_) => {}
        }
    }
    if !spec.revision.is_empty() && !revision_exists_conn(tx, &spec.revision)? {
        return Err(invalid_fact(format!("edge revision {} does not exist", spec.revision)));
    }
    let edge_id = edge_id_for(&spec.project, &spec.from_fact_id, &spec.to_fact_id, &spec.edge_type);
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO fact_edges (edge_id, project, from_fact_id, to_fact_id, edge_type, revision, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![edge_id, spec.project, spec.from_fact_id, spec.to_fact_id, spec.edge_type, spec.revision, now_rfc3339()],
    )?;
    Ok(FactEdgeReceipt {
        status: if inserted == 1 { "inserted".to_string() } else { "already_present".to_string() },
        edge_id,
        project: spec.project.clone(),
        from_fact_id: spec.from_fact_id.clone(),
        to_fact_id: spec.to_fact_id.clone(),
        edge_type: spec.edge_type.clone(),
    })
}

/// Load every durable edge. Caller visibility and revision validity are
/// applied at evaluation time; the durable set itself is project-scoped and
/// never crosses projects because writes reject cross-project endpoints.
pub(crate) fn load_fact_edges(store: &Store) -> Result<Vec<FactEdgeRow>, StoreError> {
    store.edge_scans.set(store.edge_scans.get() + 1);
    let mut stmt = store.conn.prepare(
        "SELECT e.edge_id, e.project, e.from_fact_id, e.to_fact_id, e.edge_type, e.revision,
                COALESCE(src.scope, ''), COALESCE(dst.scope, '')
         FROM fact_edges e
         LEFT JOIN facts src ON src.fact_id = e.from_fact_id
         LEFT JOIN facts dst ON dst.fact_id = e.to_fact_id
         ORDER BY e.edge_id"
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(FactEdgeRow {
            edge_id: row.get(0)?,
            project: row.get(1)?,
            from_fact_id: row.get(2)?,
            to_fact_id: row.get(3)?,
            edge_type: row.get(4)?,
            revision: row.get(5)?,
            from_scope: row.get(6)?,
            to_scope: row.get(7)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn scope_visible(read_scope: &str, fact_scope: &str) -> bool {
    read_scope.is_empty() || fact_scope.is_empty() || fact_scope.eq_ignore_ascii_case(read_scope)
}

/// The edge snapshot carries endpoint scopes even when the bounded truth
/// slice omitted an endpoint. A truncated staging edge cannot seed prod
/// uncertainty or spend its closure budget.
pub(crate) fn edge_applies_in_scope(read_scope: &str, edge: &FactEdgeRow) -> bool {
    let (from, to) = (edge.from_scope.as_str(), edge.to_scope.as_str());
    if !read_scope.is_empty() {
        return scope_visible(read_scope, from) && scope_visible(read_scope, to);
    }
    let same_scope = from.eq_ignore_ascii_case(to);
    match EdgeKind::parse(&edge.edge_type) {
        Some(EdgeKind::Corrects) => from.is_empty() || same_scope,
        Some(EdgeKind::Contradicts) => same_scope,
        Some(EdgeKind::DependsOn) => to.is_empty() || same_scope,
        _ => true,
    }
}

/// Dependency-adjusted evaluation of the whole edge graph at one as_of.
pub(crate) struct EdgeEvaluation {
    /// fact_id -> "needs_recheck" | "stale_dependency" for depends_on chains.
    pub status_overrides: HashMap<String, String>,
    /// Endpoints of contradicts edges whose sides are both effectively active,
    /// effectively-active members of mutual-correction cycles, and tied
    /// scoped-overlay singleton winners with distinct object identities.
    pub contradicted: HashSet<String>,
    /// Scoped-overlay equal-dominance singleton winners with distinct object
    /// identities. Kept distinct from `contradicted` for status application:
    /// a currently valid winner scheduled to close in the future is conflicted
    /// at this read even though its temporal status is `superseded`.
    pub scoped_conflicted: HashSet<String>,
    /// Facts suppressed because an effectively active correcting fact
    /// references them.
    pub corrected: HashSet<String>,
    /// Superseded facts that are premises of currently active dependents —
    /// the stale-dependency alert surface.
    pub stale_premises: HashSet<String>,
    /// True when the bounded fixpoint halted on round exhaustion or a
    /// repeated configuration instead of joint stability. Resolution output
    /// is identical either way — oscillating nodes already degrade to
    /// needs_recheck fail-closed — this flag only makes the halt observable.
    pub non_convergent: bool,
    /// True when any dependency subgraph exceeded the depth budget. Pure
    /// resolution observability — the degraded statuses are already applied.
    pub depth_exceeded: bool,
    /// True when any dependency subgraph exceeded the breadth budget.
    pub breadth_exceeded: bool,
    pub uncertainty_edge_visits: usize,
    /// Measured resolution work — observability only, never decision input.
    pub effective_premise_resolutions: usize,
    pub winner_candidates_examined: usize,
    pub correction_rounds: usize,
    pub uncertainty_rounds: usize,
    /// Exact per-fact degradation causes for every fact resolution drove
    /// to `needs_recheck` — never a read-wide aggregate. Facts absent here
    /// either are not needs_recheck or degraded for premise-shaped reasons
    /// (the default downstream).
    pub recheck_causes: HashMap<String, RecheckCause>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NodeStatus {
    Active,
    StaleDependency,
    NeedsRecheck,
}

impl NodeStatus {
    fn as_str(&self) -> &'static str {
        match self {
            NodeStatus::Active => "active",
            NodeStatus::StaleDependency => "stale_dependency",
            NodeStatus::NeedsRecheck => "needs_recheck",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum PremiseQuality {
    Active,
    Stale,
    Dead,
}

impl PremiseQuality {
    fn as_status(&self) -> NodeStatus {
        match self {
            PremiseQuality::Active => NodeStatus::Active,
            PremiseQuality::Stale => NodeStatus::StaleDependency,
            PremiseQuality::Dead => NodeStatus::NeedsRecheck,
        }
    }
}

/// Shared immutable evaluation context: the fact index, dependency adjacency
/// and evidence oracle are built ONCE per read and borrowed by every
/// fixpoint round — no per-round cloning of either map.
struct EvalCtx<'a> {
    depends_on_by_from: HashMap<&'a str, Vec<&'a FactEdgeRow>>,
    corrects_edges: Vec<&'a FactEdgeRow>,
    contradicts_edges: Vec<&'a FactEdgeRow>,
    facts: HashMap<&'a str, &'a FactRow>,
    scope: &'a str,
    evidence_ok: &'a HashMap<String, bool>,
    as_of_epoch: i64,
    /// Fail-closed uncertainty surface: facts whose correction or
    /// contradiction contribution cannot be determined because a resolution
    /// budget truncated the closure. They are never active premises, never
    /// suppress anything, and their own effective status is unverifiable.
    uncertain: HashSet<&'a str>,
    /// Measured resolution work: effective premise resolutions performed and
    /// winner candidates scanned across all rounds and dominance-layer
    /// passes. Pure observability — never input to any decision.
    premise_resolutions: std::cell::Cell<usize>,
    winner_candidates: std::cell::Cell<usize>,
}

impl<'a> EvalCtx<'a> {
    /// A fact is currently active when it has surviving eligible evidence,
    /// its projected effective interval covers as_of, and the projection
    /// left it in a current-truth status AT as_of. A singleton row stamped
    /// "superseded" only because a LATER write closed its interval was
    /// still true at as_of when as_of falls inside that interval — edge
    /// evaluation is pointwise in as_of exactly like belief resolution, so
    /// a premise valid on January 15 keeps its dependents active in
    /// historical January reads. Collapsed rows (valid_until == valid_from)
    /// already fail valid_time_contains, so correction/retraction
    /// suppression is unaffected.
    fn active_at(&self, fact_id: &str) -> bool {
        let Some(fact) = self.facts.get(fact_id) else { return false };
        scope_visible(self.scope, &fact.scope)
            && self.evidence_ok.get(fact_id).copied().unwrap_or(false)
            && super::truth::valid_time_contains(fact, self.as_of_epoch)
            && (matches!(fact.status.as_str(), "active" | "conflicted")
                || (fact.status == "superseded" && fact.valid_until_epoch.is_some_and(|u| self.as_of_epoch < u)))
    }

    fn slot_key(&self, fact: &'a FactRow) -> (&'a str, &'a str, &'a str, &'a str) {
        // Four-column identity: unscoped reads key per exact scope; scoped
        // reads merge scopes because scoped beliefs overlay unscoped ones.
        if self.scope.is_empty() {
            (&fact.project, &fact.subject_entity_id, &fact.predicate, &fact.scope)
        } else {
            (&fact.project, &fact.subject_entity_id, &fact.predicate, "")
        }
    }

    fn may_be_active(&self, id: &str) -> bool {
        !self.facts.contains_key(id) || self.active_at(id)
    }
}

/// Drain the uncertainty queue once over stored-edge adjacency. A node enters
/// `uncertain` at most once over the whole evaluation, so it is pushed and
/// popped at most once ACROSS ALL DRAINS — total adjacency examinations stay
/// strictly linear in the edge count no matter how many times the fixpoint
/// re-seeds the same queue.
fn drain_uncertainty<'a>(
    queue: &mut VecDeque<&'a str>,
    uncertain: &mut HashSet<&'a str>,
    causes: &mut HashMap<String, RecheckCause>,
    affected_by: &HashMap<&'a str, Vec<&'a str>>,
    visits: &mut usize,
) {
    // Cause propagation follows exactly the edges uncertainty itself
    // travels — nodes untouched by the propagation never inherit anything.
    // When several uncertain predecessors reach the SAME node their causes
    // precedence-merge (conjunctive dependence: every uncertain premise
    // genuinely contributes to the node's uncertainty). The merge is a
    // least-fixpoint over the four-level cause lattice: an upgrade requeues
    // the node so downstream nodes inherit the stronger cause, and
    // termination is guaranteed because each node's cause can strictly rise
    // at most three times.
    while let Some(id) = queue.pop_front() {
        let seed_cause = causes.get(id).copied().unwrap_or(RecheckCause::Premise);
        for &affected in affected_by.get(id).into_iter().flatten() {
            *visits += 1;
            if uncertain.insert(affected) {
                causes.insert(affected.to_string(), seed_cause);
                queue.push_back(affected);
            } else {
                let upgraded = match causes.get(affected).copied() {
                    Some(existing) => {
                        let merged = existing.merge(seed_cause);
                        if merged != existing {
                            causes.insert(affected.to_string(), merged);
                            true
                        } else {
                            false
                        }
                    }
                    None => false,
                };
                if upgraded {
                    queue.push_back(affected);
                }
            }
        }
    }
}

/// The effective resolution of one `depends_on` premise within a read: the
/// ONE classification shared by dependency partitioning, stale-premise
/// alerts and restoration-aware uncertainty propagation, so no two graph
/// consumers can ever disagree about what a premise currently means.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PremiseResolution<'a> {
    /// The premise is itself an effective dominant winner of its slot in
    /// this read scope — a direct dependency on the premise row.
    Direct(&'a str),
    /// The premise is inactive or scope-overridden, but its object value is
    /// currently carried by these dominant same-value slot winners (sorted,
    /// deduplicated) — the dependent logically relies on the carriers.
    Restored(Vec<&'a str>),
    /// Another object value dominates the premise's slot — the premise is
    /// stale truth (e.g. staging `Berlin` overriding global `Paris`).
    Superseded,
    /// The premise cannot bear truth here at all: missing, inactive,
    /// multi-valued-and-inactive, or outside the read's scope applicability.
    Unavailable,
}

/// Slot helpers over one fixed active-winner arrangement. Two lifetimes:
/// `'c` is the borrow of the evaluation context, `'a` the underlying fact
/// rows — resolution winners are fact-row references, so they remain usable
/// after the view itself is dropped (the uncertainty pass precomputes
/// restoration links, then mutates the uncertainty set the view borrowed).
struct SlotView<'c, 'a> {
    ctx: &'c EvalCtx<'a>,
    active_slots: HashMap<(&'a str, &'a str, &'a str, &'a str), Vec<&'a str>>,
}

impl<'c, 'a> SlotView<'c, 'a> {
    /// Active winners per read-visible slot over the node set the given
    /// activity oracle admits — a corrected, uncertain or inactive row is
    /// never a current winner. In scoped reads the winners are narrowed to
    /// the dominant rows by `dominance_key` (valid time, authority, then
    /// scope specificity), so a staging override ejects the global base row
    /// from the winner set even though both remain individually active.
    fn build(ctx: &'c EvalCtx<'a>, is_active: impl Fn(&str) -> bool) -> Self {
        let mut active_slots: HashMap<_, Vec<_>> = HashMap::new();
        for fact in ctx.facts.values() {
            if fact.slot_cardinality == "single" && is_active(&fact.fact_id) {
                active_slots
                    .entry(ctx.slot_key(fact))
                    .or_default()
                    .push(fact.fact_id.as_str());
            }
        }
        if !ctx.scope.is_empty() {
            for winners in active_slots.values_mut() {
                let dominance = |id: &str| super::truth::dominance_key(ctx.facts[id], ctx.scope);
                let best = winners.iter().map(|id| dominance(id)).max();
                winners.retain(|id| Some(dominance(id)) == best);
            }
        }
        SlotView { ctx, active_slots }
    }

    /// The ONE effective resolution of a `depends_on` premise edge in this
    /// read. A premise counts as direct only when it is BOTH active AND a
    /// dominant winner of its slot here — an active global row ejected by a
    /// staging override is not direct truth in the staging read, it is
    /// superseded (or restored through the overriding same-value winner).
    fn resolve_premise(&self, edge: &'a FactEdgeRow, is_active: impl Fn(&str) -> bool) -> PremiseResolution<'a> {
        self.ctx.premise_resolutions.set(self.ctx.premise_resolutions.get() + 1);
        if !edge_applies_in_scope(self.ctx.scope, edge) {
            return PremiseResolution::Unavailable;
        }
        let to = edge.to_fact_id.as_str();
        let Some(fact) = self.ctx.facts.get(to) else { return PremiseResolution::Unavailable };
        if fact.slot_cardinality != "single" {
            return if is_active(to) { PremiseResolution::Direct(to) } else { PremiseResolution::Unavailable };
        }
        let winners = self.active_slots.get(&self.ctx.slot_key(fact));
        // Direct winner check, counted EXACTLY: the membership scan
        // short-circuits at the first match, so the honest cost is the
        // comparisons actually performed — one per candidate examined up to
        // and including the match, the full vector only on a miss. An
        // inactive premise never runs the scan at all.
        if is_active(to)
            && winners.is_some_and(|w| {
                w.iter().any(|candidate| {
                    self.ctx.winner_candidates.set(self.ctx.winner_candidates.get() + 1);
                    *candidate == to
                })
            })
        {
            return PremiseResolution::Direct(to);
        }
        let premise_key = super::object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text);
        let mut same_value: Vec<&'a str> = winners
            .map(|w| {
                // Healthy-carrier scan, counted exactly per candidate
                // actually examined by the filter iteration.
                w.iter().filter(|id| {
                    self.ctx.winner_candidates.set(self.ctx.winner_candidates.get() + 1);
                    **id != to
                }).filter_map(|id| {
                    self.ctx.facts.get(id).and_then(|winner| {
                        (super::object_identity_key(winner.object_entity_id.as_deref(), &winner.object_text) == premise_key)
                            .then_some(winner.fact_id.as_str())
                    })
                }).collect()
            })
            .unwrap_or_default();
        same_value.sort_unstable();
        same_value.dedup();
        if !same_value.is_empty() {
            PremiseResolution::Restored(same_value)
        } else if winners.is_some_and(|w| !w.is_empty()) {
            PremiseResolution::Superseded
        } else {
            PremiseResolution::Unavailable
        }
    }
}

/// Iterative Tarjan strongly-connected-components over a sparse directed
/// graph. Returns components in reverse topological order of the condensation
/// (sinks first), each internally sorted — fully deterministic regardless of
/// input ordering, and immune to adversarial chain depth (no recursion).
pub(crate) fn tarjan_scc<'a>(nodes: &[&'a str], adj: &HashMap<&'a str, Vec<&'a str>>) -> Vec<Vec<&'a str>> {
    let mut index_of: HashMap<&str, usize> = HashMap::new();
    let mut lowlink: HashMap<&str, usize> = HashMap::new();
    let mut on_stack: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = Vec::new();
    let mut next_index = 0usize;
    let mut out: Vec<Vec<&str>> = Vec::new();
    let empty: Vec<&str> = Vec::new();
    for &start in nodes {
        if index_of.contains_key(start) {
            continue;
        }
        // Iterative DFS frames: (node, next child index).
        let mut call: Vec<(&str, usize)> = vec![(start, 0)];
        index_of.insert(start, next_index);
        lowlink.insert(start, next_index);
        next_index += 1;
        stack.push(start);
        on_stack.insert(start);
        while let Some((node, child_idx)) = call.last_mut() {
            let node = *node;
            let children: &[&str] = adj.get(node).unwrap_or(&empty);
            if *child_idx < children.len() {
                let child = children[*child_idx];
                *child_idx += 1;
                if !index_of.contains_key(child) {
                    index_of.insert(child, next_index);
                    lowlink.insert(child, next_index);
                    next_index += 1;
                    stack.push(child);
                    on_stack.insert(child);
                    call.push((child, 0));
                } else if on_stack.contains(child) {
                    let low = lowlink[&node].min(index_of[child]);
                    lowlink.insert(node, low);
                }
            } else {
                if lowlink[&node] == index_of[&node] {
                    let mut component = Vec::new();
                    while let Some(w) = stack.pop() {
                        on_stack.remove(w);
                        component.push(w);
                        if w == node {
                            break;
                        }
                    }
                    component.sort_unstable();
                    out.push(component);
                }
                call.pop();
                if let Some((parent, _)) = call.last() {
                    let low = lowlink[parent].min(lowlink[&node]);
                    lowlink.insert(*parent, low);
                }
            }
        }
    }
    out
}

/// Result of one depends_on evaluation pass over the active subgraph.
struct DepEval {
    /// Per-fact depends_on status for active non-corrected nodes only.
    status: HashMap<String, NodeStatus>,
    /// Exact degradation cause per needs_recheck node — budget exhaustion
    /// on the node's OWN subgraph (or the budget-driven failure of the
    /// specific carrier it relies on), never a read-wide aggregate.
    causes: HashMap<String, RecheckCause>,
    stale_premises: HashSet<String>,
    /// True when any node's dependency subgraph exceeded the depth budget —
    /// resolution observability only, never an input to truth.
    depth_exceeded: bool,
    /// True when any node's dependency subgraph exceeded the breadth budget.
    breadth_exceeded: bool,
}

/// Evaluate `depends_on` over the active-at-as_of (and non-corrected)
/// subgraph using Tarjan's SCC condensation — O(V + E), no global traversal
/// budget, no back-edge memo poisoning:
///
/// - Every SCC is one condensed node; all members inherit the worst premise
///   quality across the SCC's external outgoing edges (Dead > Stale >
///   Active), so a revoked external premise degrades an entire cycle
///   uniformly regardless of fact-ID ordering, while a pure active cycle
///   with no failing external premise stays active.
/// - External premise quality: Dead when unsupported/retracted/missing,
///   Stale when slot-superseded by a different value, Active when the slot
///   winner restored the same value.
/// - Per-SCC exact `max_outgoing_depth` in reverse topological order: 0 for
///   sinks, 1 + max(child) across condensed edges.
/// - Per-root reachable dependency count is computed independently per root
///   (never a shared global counter), so unrelated chains can never degrade
///   one another; degradation is per-node exact: a node is unverifiable iff
///   ITS OWN subgraph exceeds MAX_EDGE_DEPTH or MAX_EDGE_VISITED.
/// - Tied multi-winner restorations follow OPTION A (documented at the
///   selection pass below): the dependent relies on the single best usable
///   carrier — quality, condensed depth AND reachability all charge only
///   the selected supporting alternative, so a healthy carrier establishes
///   the restoration identically in full evaluation, search, explain and
///   profile, and an over-budget or degraded twin the dependent never
///   needed cannot inflate any of the three on any read surface.
fn eval_depends(ctx: &EvalCtx, corrected: &HashSet<String>, conflicted: &HashSet<String>) -> DepEval {
    let is_active = |id: &str| ctx.active_at(id) && !corrected.contains(id) && !ctx.uncertain.contains(id);

    // Active winners per read-visible slot over the same node set the subgraph
    // uses — a corrected or inactive row is never a current winner.
    let slots = SlotView::build(ctx, is_active);

    // Partition depends_on edges of active sources into condensed-graph
    // edges and external premises. Value restoration is routed THROUGH the
    // restoring winner rather than short-circuited: when an inactive
    // superseded premise's value currently wins its slot, the dependent
    // logically relies on the winner, so the winner's own finalized SCC
    // quality, depth and reachability must propagate. A single winner
    // becomes an ordinary condensed edge (exact through Tarjan, including
    // restoration cycles); a multi-winner tie additionally records a
    // restoration group whose quality is the BEST (least-bad) among the
    // winners — the value stands as long as any one carrier is reliable.
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut externals: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut restore_groups: HashMap<&str, Vec<Vec<&str>>> = HashMap::new();
    let mut restore_edges: HashSet<(&str, &str)> = HashSet::new();
    let mut stale_externals: HashSet<(&str, &str)> = HashSet::new();
    // Resolution then partition: every premise resolution is computed once
    // up front, so the direct-edge set is COMPLETE before any restoration
    // classification consumes it — a direct depends_on edge keeps its
    // winner conjunctive regardless of the relative order the two edges
    // happen to load in.
    let mut resolved = Vec::new();
    for (from, edge_list) in &ctx.depends_on_by_from {
        if !is_active(from) {
            continue;
        }
        for edge in edge_list {
            let to = edge.to_fact_id.as_str();
            if to == *from {
                continue;
            }
            resolved.push((*from, to, slots.resolve_premise(edge, is_active)));
        }
    }
    let mut direct_edges: HashSet<(&str, &str)> = HashSet::new();
    for &(from, _, ref resolution) in &resolved {
        if let PremiseResolution::Direct(to) = resolution {
            direct_edges.insert((from, *to));
        }
    }
    for (from, to, resolution) in resolved {
        match resolution {
            PremiseResolution::Direct(to) => {
                adj.entry(from).or_default().push(to);
            }
            PremiseResolution::Restored(winners) => {
                for winner in &winners {
                    if *winner == from {
                        continue;
                    }
                    adj.entry(from).or_default().push(*winner);
                    // A restoration edge must never mask an independent
                    // DIRECT depends_on edge to the same winner: when the
                    // dependent relies on the winner in its own right, the
                    // winner's quality is worst-of conjunctive like any
                    // other premise, not best-of across the tie group.
                    if winners.len() > 1 && !direct_edges.contains(&(from, *winner)) {
                        restore_edges.insert((from, *winner));
                    }
                }
                if winners.len() > 1 {
                    restore_groups.entry(from).or_default().push(winners);
                }
            }
            PremiseResolution::Superseded => {
                stale_externals.insert((from, to));
                externals.entry(from).or_default().push(to);
            }
            PremiseResolution::Unavailable => {
                // A dependency still requires its premise when the premise
                // is outside the read's scope, missing or inactive. It
                // cannot be restored by a slot winner or counted as a
                // superseded premise — dead, never merely stale.
                externals.entry(from).or_default().push(to);
            }
        }
    }

    // Node set: every active participant in the depends_on graph, sources
    // and targets alike, sorted for deterministic iteration.
    let mut node_set: Vec<&str> = Vec::new();
    {
        let mut seen = HashSet::new();
        for (from, targets) in &adj {
            if seen.insert(*from) {
                node_set.push(from);
            }
            for to in targets {
                if seen.insert(*to) {
                    node_set.push(to);
                }
            }
        }
        for from in externals.keys() {
            if seen.insert(*from) {
                node_set.push(from);
            }
        }
        node_set.sort_unstable();
    }
    for targets in adj.values_mut() {
        targets.sort_unstable();
        targets.dedup();
    }
    for targets in externals.values_mut() {
        targets.sort_unstable();
        targets.dedup();
    }

    let sccs = tarjan_scc(&node_set, &adj);
    let mut scc_of: HashMap<&str, usize> = HashMap::new();
    for (idx, members) in sccs.iter().enumerate() {
        for member in members {
            scc_of.insert(member, idx);
        }
    }
    // Conflicted-premise propagation (see module doc): a conflicted member
    // of a multi-node SCC is circularly depended upon by every other member
    // — the whole SCC is unsettled for its dependents. The conflicted
    // members themselves keep their own status (per-node pass below), but
    // every edge INTO the tainted SCC contributes Dead quality upward.
    let scc_intra_conflicted: Vec<bool> = sccs
        .iter()
        .map(|members| members.len() > 1 && members.iter().any(|member| conflicted.contains(*member)))
        .collect();

    // Tarjan emits sinks first, so children are always evaluated before
    // their parents: one pass in emission order propagates both premise
    // quality and exact condensed depth.
    // Tarjan emits sinks first, so children are always evaluated before
    // their parents: one pass in emission order propagates premise quality,
    // restoration inheritance and exact condensed depth. Restoration edges
    // are part of the condensed graph (depth, breadth and cycle structure
    // all count), but their QUALITY contribution is per-group best-of
    // instead of worst-of — the restored value is as reliable as its best
    // carrier, while ordinary premises remain worst-of conjunctive.
    let mut scc_quality: Vec<PremiseQuality> = vec![PremiseQuality::Active; sccs.len()];
    // Parallel per-SCC cause channel: the exact reason the SCC's worst
    // quality contributor degraded — carried alongside the quality merge so
    // a dependent inheriting a failure inherits its precise cause (budget
    // exhaustion versus premise-shaped failure) rather than guessing.
    let mut scc_cause: Vec<Option<RecheckCause>> = vec![None; sccs.len()];
    let mut scc_depth: Vec<usize> = vec![0; sccs.len()];
    // OPTION A — unified alternative-carrier budget semantics. A tied
    // restoration group is logically ONE premise supported by alternative
    // carriers: the dependent relies on the best usable carrier, never on
    // the union of all of them. Quality, depth AND reachability therefore
    // all follow the single SELECTED supporting carrier per group — a
    // healthy alternative establishes the restoration everywhere, and an
    // over-budget or degraded twin the dependent never needed cannot
    // inflate the dependent's depth, reachability or quality in any read.
    // The selection is rank-ordered: conclusive quality first (an
    // over-budget or conflicted carrier is Dead to its dependents), then
    // budget pressure, then condensed cost, then a deterministic id
    // tiebreak. A carrier the dependent ALSO requires through an
    // independent direct depends_on edge is never disjunctive — it was
    // kept out of restore_edges at partition time, so it stays conjunctive
    // here automatically. One reverse-topological pass maintains finalized
    // quality, depth, per-node reachability and the selected adjacency:
    // Tarjan emits child SCCs before their parents, so every carrier's own
    // budget state is final before any dependent scores it.
    let mut selected_adj: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut node_reachable: HashMap<&str, usize> = HashMap::new();
    let mut status: HashMap<String, NodeStatus> = HashMap::new();
    let mut causes: HashMap<String, RecheckCause> = HashMap::new();
    let mut stale_premises = HashSet::new();
    let mut depth_exceeded = false;
    let mut breadth_exceeded = false;
    // Quality-merge helper: when the incoming quality is strictly worse it
    // replaces cause outright; on ties the causes precedence-merge, so a
    // node failing for several reasons reports the higher-priority one.
    fn merge_quality(worst: &mut PremiseQuality, cause: &mut Option<RecheckCause>, quality: PremiseQuality, incoming: Option<RecheckCause>) {
        if quality > *worst {
            *worst = quality;
            *cause = incoming;
        } else if quality == *worst {
            *cause = match (*cause, incoming) {
                (Some(a), Some(b)) => Some(a.merge(b)),
                (a, b) => a.or(b),
            };
        }
    }
    for (idx, members) in sccs.iter().enumerate() {
        let mut worst = PremiseQuality::Active;
        let mut worst_cause: Option<RecheckCause> = None;
        let mut max_child_depth: Option<usize> = None;
        for member in members {
            let mut selected: Vec<&str> = Vec::new();
            for target in externals.get(member).into_iter().flatten() {
                // Restored premises never reach this table — they were
                // routed through their winners — so a superseded external is
                // exactly a slot loser whose value did not return. The
                // quality recorded at partition time is authoritative: the
                // ONE shared resolution, never re-derived downstream.
                let quality = if stale_externals.contains(&(*member, *target)) {
                    PremiseQuality::Stale
                } else {
                    PremiseQuality::Dead
                };
                // A dead external is premise-shaped failure: missing,
                // inactive, retracted or outside the read's scope.
                let cause = (quality == PremiseQuality::Dead).then_some(RecheckCause::Premise);
                merge_quality(&mut worst, &mut worst_cause, quality, cause);
            }
            for child in adj.get(member).into_iter().flatten() {
                let child_scc = scc_of[child];
                // Conjunctive edges — everything except multi-winner
                // restoration links — stay in the selected adjacency exactly
                // as before: intra-SCC ring edges, direct premises, and any
                // carrier the dependent independently requires in its own
                // right.
                if !restore_edges.contains(&(*member, *child)) {
                    selected.push(*child);
                }
                if child_scc == idx {
                    continue;
                }
                // Depending on conflicted — unsettled — truth is depending
                // on a failed premise, regardless of the premise's own
                // dependency health. Over-budget truth is likewise
                // unverifiable for the dependent — though under Option A
                // the conjunctive parent reaches the child's whole subgraph
                // through its own walk and blows the same budget anyway.
                let child_over_budget = scc_depth[child_scc] > MAX_EDGE_DEPTH
                    || node_reachable.get(child).copied().unwrap_or(0) > MAX_EDGE_VISITED;
                let child_quality = if conflicted.contains(*child) || scc_intra_conflicted[child_scc] || child_over_budget {
                    PremiseQuality::Dead
                } else {
                    scc_quality[child_scc]
                };
                // The dependent inherits the precise failure cause of the
                // carrier it relies on: budget exhaustion stays budget-shaped
                // (depth OR breadth — precedence merge when both), conflicted
                // premises are premise-shaped, and a child degraded for its
                // own reasons passes its exact cause upward.
                let child_cause = if conflicted.contains(*child) || scc_intra_conflicted[child_scc] {
                    Some(RecheckCause::Premise)
                } else if child_over_budget {
                    let depth_over = scc_depth[child_scc] > MAX_EDGE_DEPTH;
                    let breadth_over = node_reachable.get(child).copied().unwrap_or(0) > MAX_EDGE_VISITED;
                    match (depth_over, breadth_over) {
                        (true, true) => Some(RecheckCause::DepthExceeded.merge(RecheckCause::BreadthExceeded)),
                        (true, false) => Some(RecheckCause::DepthExceeded),
                        (false, true) => Some(RecheckCause::BreadthExceeded),
                        (false, false) => None,
                    }
                } else if child_quality == PremiseQuality::Dead {
                    scc_cause[child_scc]
                } else {
                    None
                };
                // Only conjunctive children charge quality and depth: a
                // multi-winner restoration link costs exactly what its
                // SELECTED carrier costs — scored below — never what its
                // pruned twins would have.
                if !restore_edges.contains(&(*member, *child)) {
                    merge_quality(&mut worst, &mut worst_cause, child_quality, child_cause);
                    max_child_depth = Some(max_child_depth.map_or(scc_depth[child_scc], |d: usize| d.max(scc_depth[child_scc])));
                }
            }
            for group in restore_groups.get(member).into_iter().flatten() {
                // Rank every tied carrier from its already-finalized state
                // and select the single minimum: the carrier the dependent
                // actually relies on. Intra-SCC circular self-restoration is
                // neutral — zero external depth or reachability cost,
                // matching pure active cycles.
                let mut best: Option<(PremiseQuality, bool, bool, usize, usize, &str)> = None;
                for winner in group {
                    let key = if scc_of[*winner] == idx {
                        (PremiseQuality::Active, false, false, 0usize, 0usize, *winner)
                    } else {
                        let w_scc = scc_of[*winner];
                        let w_reach = node_reachable.get(winner).copied().unwrap_or(0);
                        let w_over_budget = scc_depth[w_scc] > MAX_EDGE_DEPTH || w_reach > MAX_EDGE_VISITED;
                        let w_quality = if conflicted.contains(*winner) || scc_intra_conflicted[w_scc] || w_over_budget {
                            PremiseQuality::Dead
                        } else {
                            scc_quality[w_scc]
                        };
                        let step_depth = scc_depth[w_scc] + 1;
                        (w_quality, step_depth > MAX_EDGE_DEPTH, w_reach > MAX_EDGE_VISITED, step_depth, w_reach, *winner)
                    };
                    best = Some(best.map_or(key, |b| b.min(key)));
                }
                if let Some((w_quality, _, _, _, _, best_w)) = best {
                    // Depth and reachability follow ONLY the selected
                    // supporting alternative — never an unnecessary
                    // over-budget twin.
                    if !selected.contains(&best_w) {
                        selected.push(best_w);
                    }
                    let w_cause = if w_quality == PremiseQuality::Dead {
                        let w_scc = scc_of[best_w];
                        if conflicted.contains(best_w) || scc_intra_conflicted[w_scc] {
                            Some(RecheckCause::Premise)
                        } else {
                            let depth_over = scc_depth[w_scc] > MAX_EDGE_DEPTH;
                            let breadth_over = node_reachable.get(best_w).copied().unwrap_or(0) > MAX_EDGE_VISITED;
                            match (depth_over, breadth_over) {
                                (true, true) => Some(RecheckCause::DepthExceeded.merge(RecheckCause::BreadthExceeded)),
                                (true, false) => Some(RecheckCause::DepthExceeded),
                                (false, true) => Some(RecheckCause::BreadthExceeded),
                                (false, false) => scc_cause[w_scc],
                            }
                        }
                    } else {
                        None
                    };
                    merge_quality(&mut worst, &mut worst_cause, w_quality, w_cause);
                    if scc_of[best_w] != idx {
                        max_child_depth = Some(max_child_depth.map_or(scc_depth[scc_of[best_w]], |d: usize| d.max(scc_depth[scc_of[best_w]])));
                    }
                }
            }
            selected.sort_unstable();
            selected.dedup();
            selected_adj.insert(*member, selected);
        }
        scc_quality[idx] = worst;
        scc_cause[idx] = worst_cause;
        scc_depth[idx] = max_child_depth.map_or(0, |d| d + 1);
        // Per-node final status within the same reverse-topological pass:
        // every descendant SCC's selected adjacency is already finalized,
        // so the breadth walk charges exactly the carriers the dependent
        // relies on — and never a pruned alternative.
        for member in members {
            let mut node_status = scc_quality[idx].as_status();
            // The node's exact degradation cause assembles from independent
            // evidence channels, precedence-merged: inherited premise
            // failure, conflicted-premise circularity, and the node's OWN
            // depth/breadth budget exhaustion. A node whose own subgraph is
            // inside both budgets never carries a budget cause — no matter
            // what the aggregate read completeness says elsewhere.
            let mut node_cause: Option<RecheckCause> = if scc_quality[idx] == PremiseQuality::Dead {
                Some(scc_cause[idx].unwrap_or(RecheckCause::Premise))
            } else {
                None
            };
            // Every degradation channel is measured independently and the
            // causes precedence-merge: a node both premise-degraded AND over
            // the depth budget reports the depth cause, never the weaker
            // premise-shaped one. Reachability is measured unconditionally —
            // parents need the exact count when scoring this node as a
            // carrier — so the breadth channel costs nothing extra.
            // Circular dependence on a conflicted member unsettles every
            // OTHER member of the SCC; the conflicted members themselves
            // keep their conflicted status (they are the unsettled truth,
            // not victims of it).
            let intra_conflicted = scc_intra_conflicted[idx] && !conflicted.contains(*member);
            let depth_over = scc_depth[idx] > MAX_EDGE_DEPTH;
            let reachable = reachable_count(&selected_adj, &externals, member);
            node_reachable.insert(*member, reachable);
            let breadth_over = reachable > MAX_EDGE_VISITED;
            if depth_over {
                depth_exceeded = true;
            }
            if breadth_over {
                breadth_exceeded = true;
            }
            if node_status != NodeStatus::NeedsRecheck && (intra_conflicted || depth_over || breadth_over) {
                node_status = NodeStatus::NeedsRecheck;
            }
            if intra_conflicted {
                node_cause = Some(node_cause.map_or(RecheckCause::Premise, |c| c.merge(RecheckCause::Premise)));
            }
            if depth_over {
                node_cause = Some(node_cause.map_or(RecheckCause::DepthExceeded, |c| c.merge(RecheckCause::DepthExceeded)));
            }
            if breadth_over {
                node_cause = Some(node_cause.map_or(RecheckCause::BreadthExceeded, |c| c.merge(RecheckCause::BreadthExceeded)));
            }
            if node_status == NodeStatus::NeedsRecheck {
                causes.insert((*member).to_string(), node_cause.unwrap_or(RecheckCause::Premise));
            }
            status.insert((*member).to_string(), node_status);
        }
    }
    // Stale-premise alert surface: premises of stale dependents whose ONE
    // shared resolution is exactly `Superseded` — a different value
    // dominates the slot in this read scope. Restored or unavailable
    // premises never alert: restoration means the value survived, and an
    // unavailable premise is dead truth rather than outdated truth.
    for (fact_id, node_status) in &status {
        if *node_status != NodeStatus::StaleDependency {
            continue;
        }
        for edge in ctx.depends_on_by_from.get(fact_id.as_str()).into_iter().flatten() {
            if matches!(slots.resolve_premise(edge, is_active), PremiseResolution::Superseded) {
                stale_premises.insert(edge.to_fact_id.clone());
            }
        }
    }
    DepEval { status, causes, stale_premises, depth_exceeded, breadth_exceeded }
}

/// Distinct nodes reachable from `root` through depends_on edges, computed
/// independently per root with a hard per-traversal bound — never a shared
/// global counter, so one adversarial chain cannot consume another fact's
/// budget. Nodes with zero outgoing edges fast-path to 0.
fn reachable_count(adj: &HashMap<&str, Vec<&str>>, externals: &HashMap<&str, Vec<&str>>, root: &str) -> usize {
    let no_outgoing = adj.get(root).is_none_or(|targets| targets.is_empty())
        && externals.get(root).is_none_or(|targets| targets.is_empty());
    if no_outgoing {
        return 0;
    }
    // Walk ACTIVE edges only. An inactive or superseded premise is a leaf of
    // the dependency surface — its quality (Dead/Stale) already degrades the
    // dependent through SCC premise quality, so the dead premise's own
    // transitive past must never inflate this root's breadth. Otherwise
    // A -> B(superseded) -> 300 historical premises would flip A from the
    // correct stale_dependency into a spurious needs_recheck.
    let mut seen: HashSet<&str> = HashSet::new();
    let mut stack: Vec<&str> = vec![root];
    while let Some(node) = stack.pop() {
        if !seen.insert(node) {
            continue;
        }
        if seen.len() > MAX_EDGE_VISITED {
            return seen.len();
        }
        for target in adj.get(node).into_iter().flatten() {
            if !seen.contains(target) {
                stack.push(target);
            }
        }
        // External premises count as leaves (+1 each, deduplicated into the
        // same seen-set so repeats across the traversal are free) but are
        // never traversed past.
        for target in externals.get(node).into_iter().flatten() {
            seen.insert(target);
            if seen.len() > MAX_EDGE_VISITED {
                return seen.len();
            }
        }
    }
    seen.len()
}

/// Conflicted-truth surface for one round: members of effective
/// mutual-correction cycles plus endpoints of `contradicts` edges, but only
/// where both endpoints are effectively active. Computed as a pure function
/// of the round's effective-activity oracle so the stratified fixpoint can
/// iterate the (corrected, contradicted) pair to joint stability.
fn compute_contradicted(
    ctx: &EvalCtx,
    effectively_active: &dyn Fn(&str) -> bool,
) -> HashSet<String> {
    let mut eff_adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for edge in &ctx.corrects_edges {
        if effectively_active(&edge.from_fact_id) && effectively_active(&edge.to_fact_id) {
            eff_adj
                .entry(edge.from_fact_id.as_str())
                .or_default()
                .push(edge.to_fact_id.as_str());
        }
    }
    let mut eff_nodes: Vec<&str> = Vec::new();
    {
        let mut seen = HashSet::new();
        for (from, targets) in &eff_adj {
            if seen.insert(*from) {
                eff_nodes.push(from);
            }
            for to in targets {
                if seen.insert(*to) {
                    eff_nodes.push(to);
                }
            }
        }
        eff_nodes.sort_unstable();
    }
    for targets in eff_adj.values_mut() {
        targets.sort_unstable();
        targets.dedup();
    }
    let mut contradicted = HashSet::new();
    for members in tarjan_scc(&eff_nodes, &eff_adj) {
        if members.len() > 1 {
            for member in members {
                contradicted.insert(member.to_string());
            }
        }
    }
    for edge in &ctx.contradicts_edges {
        if effectively_active(&edge.from_fact_id) && effectively_active(&edge.to_fact_id) {
            contradicted.insert(edge.from_fact_id.clone());
            contradicted.insert(edge.to_fact_id.clone());
        }
    }
    contradicted
}

/// Equal-dominance scoped-overlay singleton conflict surface for one fixpoint
/// round. Scoped reads collapse case-variant scoped lanes and global base rows
/// into one logical slot; tied winners with different object identities are
/// unsettled truth and must participate in dependency degradation and
/// correction gating inside the edge fixpoint itself. Unscoped reads keep
/// case-exact independent lanes and return an empty set.
fn scoped_conflicted_at_round(ctx: &EvalCtx, corrected: &HashSet<String>) -> HashSet<String> {
    let mut out = HashSet::new();
    if ctx.scope.is_empty() {
        return out;
    }
    let mut slots: HashMap<(&str, &str, &str), Vec<&FactRow>> = HashMap::new();
    for fact in ctx.facts.values() {
        if fact.slot_cardinality == "single"
            && ctx.active_at(&fact.fact_id)
            && !corrected.contains(&fact.fact_id)
        {
            slots
                .entry((fact.project.as_str(), fact.subject_entity_id.as_str(), fact.predicate.as_str()))
                .or_default()
                .push(*fact);
        }
    }
    for candidates in slots.values() {
        let Some(best) = candidates
            .iter()
            .map(|fact| super::truth::dominance_key(fact, ctx.scope))
            .max()
        else {
            continue;
        };
        let winners: Vec<&&FactRow> = candidates
            .iter()
            .filter(|fact| super::truth::dominance_key(fact, ctx.scope) == best)
            .collect();
        let distinct_objects: HashSet<String> = winners
            .iter()
            .map(|fact| super::object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text))
            .collect();
        if distinct_objects.len() >= 2 {
            for fact in winners {
                out.insert(fact.fact_id.clone());
            }
        }
    }
    out
}

/// Evaluate every edge over the post-projection fact rows. `evidence_ok`
/// carries, per fact, whether any caller-eligible non-revoked evidence backs
/// it at this as_of; it is computed by the caller because it needs
/// citation-ledger access.
///
/// Edge composition is deterministic and stratified:
///
/// 1. Mutual `corrects` cycles among active nodes never suppress each
///    other — their members surface as conflicted instead.
/// 2. A bounded fixpoint (at most MAX_EDGE_DEPTH rounds) alternates
///    depends_on evaluation over active non-corrected nodes with acyclic
///    corrects propagation from EFFECTIVELY active sources: a correction
///    that is itself needs_recheck or stale_dependency never suppresses its
///    target, and a corrected fact is an inactive premise for its own
///    dependents. Exact state repetition or budget exhaustion marks the
///    oscillating nodes needs_recheck and halts deterministically.
/// 3. `contradicts` evaluates LAST, only when both endpoints are
///    effectively active (active at as_of, uncorrected, neither
///    needs_recheck nor stale_dependency).
pub(crate) fn evaluate_edges(
    edges: &[&FactEdgeRow],
    facts: &[FactRow],
    evidence_ok: &HashMap<String, bool>,
    as_of_epoch: i64,
    scope: &str,
    unloaded_neighbors: &HashSet<String>,
    unloaded_causes: &HashMap<String, RecheckCause>,
) -> EdgeEvaluation {
    let mut ctx = EvalCtx {
        depends_on_by_from: HashMap::new(),
        corrects_edges: Vec::new(),
        contradicts_edges: Vec::new(),
        facts: facts.iter().map(|f| (f.fact_id.as_str(), f)).collect(),
        evidence_ok,
        as_of_epoch,
        scope,
        uncertain: unloaded_neighbors.iter().map(String::as_str).collect(),
        premise_resolutions: std::cell::Cell::new(0),
        winner_candidates: std::cell::Cell::new(0),
    };
    // Uncertainty provenance seeded from the closure's exact per-neighbor
    // rejection causes: a depth-truncated premise degrades its dependents
    // for depth reasons, a breadth-truncated one for breadth reasons, and a
    // neighbor absent for truth-shaped reasons defaults to Premise. The map
    // travels with the uncertainty set through every drain below.
    let mut uncertain_causes: HashMap<String, RecheckCause> = HashMap::new();
    for neighbor in unloaded_neighbors {
        let cause = unloaded_causes.get(neighbor).copied().unwrap_or(RecheckCause::Premise);
        uncertain_causes.insert(neighbor.clone(), cause);
    }
    // Follow uncertainty from missing premises to their dependents, from
    // unverifiable correctors to their targets, and across contradictions in
    // both directions. A conclusively inactive fact's historical premises
    // cannot make its current status uncertain.
    let mut affected_by: HashMap<&str, Vec<&str>> = HashMap::new();
    for &edge in edges {
        let from = edge.from_fact_id.as_str();
        let to = edge.to_fact_id.as_str();
        let applies = edge_applies_in_scope(scope, edge);
        match EdgeKind::parse(&edge.edge_type) {
            Some(EdgeKind::DependsOn) => {
                ctx.depends_on_by_from.entry(from).or_default().push(edge);
                if applies && ctx.may_be_active(from) {
                    affected_by.entry(to).or_default().push(from);
                }
            }
            Some(EdgeKind::Corrects) if applies => {
                ctx.corrects_edges.push(edge);
                if ctx.may_be_active(from) {
                    affected_by.entry(from).or_default().push(to);
                }
            }
            Some(EdgeKind::Contradicts) if applies => {
                ctx.contradicts_edges.push(edge);
                if ctx.may_be_active(from) {
                    affected_by.entry(from).or_default().push(to);
                }
                if ctx.may_be_active(to) {
                    affected_by.entry(to).or_default().push(from);
                }
            }
            _ => {}
        }
    }

    // Dynamic post-fixpoint dominance-layer uncertainty analysis pre-index.
    // Static pre-fixpoint winner snapshots cannot capture how `corrected`
    // and `uncertain` re-arrange dominance layers during the fixpoint — a
    // corrected scoped override can expose a lower same-value restoration
    // layer, and a truncated higher layer can re-eject what the pre-pass
    // never wired — so the layer structure is evaluated POST-fixpoint
    // against the converged round state instead. These two indexes are the
    // only inputs that stay constant across outer passes: which singletons
    // CAN carry their slots at all, and which dependents listen to each
    // singleton slot.
    let mut slot_candidates: HashMap<(&str, &str, &str, &str), Vec<&FactRow>> = HashMap::new();
    for fact in ctx.facts.values() {
        if fact.slot_cardinality == "single" && ctx.active_at(&fact.fact_id) {
            slot_candidates.entry(ctx.slot_key(fact)).or_default().push(*fact);
        }
    }
    if !scope.is_empty() {
        for candidates in slot_candidates.values_mut() {
            candidates.sort_by(|a, b| {
                super::truth::dominance_key(b, scope).cmp(&super::truth::dominance_key(a, scope)).then_with(|| a.fact_id.cmp(&b.fact_id))
            });
        }
    } else {
        for candidates in slot_candidates.values_mut() {
            candidates.sort_unstable_by(|a, b| a.fact_id.cmp(&b.fact_id));
        }
    }
    type SlotKey<'a> = (&'a str, &'a str, &'a str, &'a str);
    let mut singleton_dependents_by_slot: HashMap<SlotKey, Vec<(&str, &FactEdgeRow)>> = HashMap::new();
    for (from, edge_list) in &ctx.depends_on_by_from {
        if !ctx.facts.contains_key(*from) || !ctx.active_at(from) {
            continue;
        }
        for edge in edge_list {
            if !edge_applies_in_scope(scope, edge) {
                continue;
            }
            if let Some(to_fact) = ctx.facts.get(edge.to_fact_id.as_str()) {
                if to_fact.slot_cardinality == "single" {
                    singleton_dependents_by_slot
                        .entry(ctx.slot_key(to_fact))
                        .or_default()
                        .push((*from, *edge));
                }
            }
        }
    }

    // Breadth-first uncertainty propagation. Every node enters the
    // uncertainty set at most once, so it is pushed and popped at most once
    // across ALL drains of this queue (initial plus post-fixpoint
    // re-drains): total edge examinations over the whole evaluation stay
    // strictly linear in the adjacency size.
    let mut queue: VecDeque<&str> = ctx.uncertain.iter().copied().collect();
    let mut uncertainty_edge_visits = 0;
    drain_uncertainty(&mut queue, &mut ctx.uncertain, &mut uncertain_causes, &affected_by, &mut uncertainty_edge_visits);

    // Pre-index corrects edges by target once — the oscillation halt and
    // the per-round graph construction otherwise rescan the full edge list
    // quadratically.
    let mut corrects_by_to: HashMap<&str, Vec<&FactEdgeRow>> = HashMap::new();
    for edge in &ctx.corrects_edges {
        corrects_by_to.entry(edge.to_fact_id.as_str()).or_default().push(edge);
    }

    // Static temporal confliction: singleton rows whose projection at this
    // as_of landed on a contested interval. Pointwise in as_of exactly like
    // the projection — a fact conflicted in January is a healthy premise
    // for a February read whose interval is clean.
    let temporal_conflicted: HashSet<String> = ctx
        .facts
        .values()
        .filter(|fact| fact.status == "conflicted")
        .map(|fact| fact.fact_id.clone())
        .collect();

    // Stratified fixpoint over the (corrected, contradicted) pair:
    // depends_on statuses, correction suppression and the conflicted
    // surface feed each other, so iterate to joint stability. Each round
    // resolves correction propagation in ONE topological pass over the
    // round's corrects SCC condensation (sinks emitted first, so iterating
    // in reverse processes root correctors before their targets): an
    // acyclic correction chain of any length settles inside round 1 instead
    // of advancing one hop per round, and never trips the oscillation
    // guard. Contradicted premises feed the NEXT round's depends_on
    // evaluation as failed-quality premises, so dependents of unsettled
    // truth degrade fail-closed while contradiction endpoints keep their
    // own status — convergence in non-pathological graphs is monotone and
    // fast because endpoints never degrade from their own confliction.
    let mut depth_exceeded_any = false;
    let mut breadth_exceeded_any = false;
    let mut non_convergent_any = false;
    // Measured work counters: total inner fixpoint iterations and total
    // outer dominance-layer passes across the whole evaluation.
    let mut correction_rounds = 0usize;
    let mut uncertainty_rounds = 0usize;
    // Outer restoration-uncertainty loop: the fixpoint can expose dependents
    // whose multi-winner restoration degraded because every CONCLUSIVE
    // carrier is dead while the only remaining carriers are uncertain —
    // that hybrid state means the dependent itself is unverifiable. Each
    // pass either terminates or adds at least one node to the monotone
    // uncertainty set, so the loop is bounded by the node count; the BFS
    // re-drains the same queue and never revisits an edge.
    let (final_status, final_causes, stale_premises, final_contradicted, final_scoped_conflicted, corrected) = loop {
        let mut corrected: HashSet<String> = HashSet::new();
        // Edge-derived conflict input from the prior round. Scoped-overlay
        // conflict is recomputed for the CURRENT round below and tracked in
        // the combined convergence surface, never carried forward stale.
        let mut contradicted: HashSet<String> = HashSet::new();
        let mut combined_contradicted: HashSet<String> = HashSet::new();
        let mut history: Vec<(HashSet<String>, HashSet<String>)> = Vec::new();
        let mut rounds = 0usize;
        let max_rounds = MAX_EDGE_DEPTH + 2;
        let (round_status, round_causes, round_stale, round_contra, round_scoped, non_convergent) = loop {
        rounds += 1;
        let round_scoped_conflicted = scoped_conflicted_at_round(&ctx, &corrected);
        let mut conflicted_input = temporal_conflicted.clone();
        conflicted_input.extend(contradicted.iter().cloned());
        conflicted_input.extend(round_scoped_conflicted.iter().cloned());
        let dep = eval_depends(&ctx, &corrected, &conflicted_input);
        depth_exceeded_any |= dep.depth_exceeded;
        breadth_exceeded_any |= dep.breadth_exceeded;
        let dep_ok = |id: &str| -> bool {
            ctx.active_at(id)
                // A temporally conflicted fact is unsettled truth: it cannot
                // unilaterally suppress another fact through corrects.
                && ctx.facts.get(id).is_some_and(|fact| fact.status != "conflicted")
                && !ctx.uncertain.contains(id)
                && !round_scoped_conflicted.contains(id)
                && !matches!(dep.status.get(id), Some(NodeStatus::NeedsRecheck) | Some(NodeStatus::StaleDependency))
        };

        // Round-local corrects graph over dependency-healthy endpoints only:
        // an invalidated correction never suppresses, and correction of an
        // already-degraded target is moot.
        let mut round_adj: HashMap<&str, Vec<&str>> = HashMap::new();
        for edge in &ctx.corrects_edges {
            if dep_ok(&edge.from_fact_id) && dep_ok(&edge.to_fact_id) {
                round_adj
                    .entry(edge.from_fact_id.as_str())
                    .or_default()
                    .push(edge.to_fact_id.as_str());
            }
        }
        let mut round_nodes: Vec<&str> = Vec::new();
        {
            let mut seen = HashSet::new();
            for (from, targets) in &round_adj {
                if seen.insert(*from) {
                    round_nodes.push(from);
                }
                for to in targets {
                    if seen.insert(*to) {
                        round_nodes.push(to);
                    }
                }
            }
            round_nodes.sort_unstable();
        }
        for targets in round_adj.values_mut() {
            targets.sort_unstable();
            targets.dedup();
        }
        let round_sccs = tarjan_scc(&round_nodes, &round_adj);

        // Topological suppression pass, roots first: a corrector suppressed
        // by an already-processed corrector is in `next` and its own
        // corrections are inert — so F0->F1->...->F8 alternates exactly
        // active/superseded within this single pass. Mutual-correction SCC
        // members never suppress each other (circular priority is conflict,
        // not supersession) but still correct facts outside the cycle.
        let mut next: HashSet<String> = HashSet::new();
        for members in round_sccs.iter().rev() {
            let member_set: HashSet<&str> = members.iter().copied().collect();
            for &u in members {
                // Roots-first topological ordering already evaluates this
                // round's correctors before their targets — a stale
                // previous-round `corrected` membership must not skip the
                // corrector here, or a corrector that just became invalid
                // takes an extra lag round to release its target (spending
                // the bounded round budget for no semantic gain).
                if next.contains(u) {
                    continue;
                }
                for target in round_adj.get(u).into_iter().flatten() {
                    // Mutual-correction peers never suppress each other —
                    // circular priority is a conflict, not a supersession —
                    // but an uncorrected member's corrections of facts
                    // OUTSIDE the cycle still apply.
                    if members.len() > 1 && member_set.contains(target) {
                        continue;
                    }
                    next.insert((*target).to_string());
                }
            }
        }

        // Joint effective activity for THIS round's candidate state: the
        // fresh correction set, never the previous round's — the
        // contradicted surface must reflect the same round that produced it.
        let effectively_active = |id: &str| -> bool {
            ctx.active_at(id)
                && !next.contains(id)
                && !ctx.uncertain.contains(id)
                && !matches!(dep.status.get(id), Some(NodeStatus::NeedsRecheck) | Some(NodeStatus::StaleDependency))
        };
        // Contradicts last within the round: both endpoints must be
        // effectively active. Mutual correction surfaces as conflicted
        // through the same channel — but the cycle structure is computed
        // over EFFECTIVELY active endpoints only: when one side of a mutual
        // correction is degraded (needs_recheck, stale), the circularity is
        // broken and the surviving side is cleanly active with zero
        // residual false conflict.
        let round_edge_contradicted = compute_contradicted(&ctx, &effectively_active);
        let mut round_contradicted = round_edge_contradicted.clone();
        round_contradicted.extend(round_scoped_conflicted.iter().cloned());

        if next == corrected && round_contradicted == combined_contradicted {
            break (dep.status, dep.causes, dep.stale_premises, round_contradicted, round_scoped_conflicted, false);
        }
        if rounds >= max_rounds
            || history.iter().any(|(prior_corrected, prior_contradicted)| {
                prior_corrected == &next && prior_contradicted == &round_contradicted
            })
        {
            // Mixed depends_on/corrects/contradicts oscillation:
            // deterministic halt. Nodes whose correction or confliction
            // membership toggles — plus the active sources correcting them
            // — are unverifiable, never oscillating output.
            let mut oscillating: HashSet<String> = next.symmetric_difference(&corrected).cloned().collect();
            for id in round_contradicted.symmetric_difference(&combined_contradicted) {
                oscillating.insert(id.clone());
            }
            let diff: Vec<String> = oscillating.iter().cloned().collect();
            for id in &diff {
                for edge in corrects_by_to.get(id.as_str()).into_iter().flatten() {
                    if ctx.active_at(&edge.from_fact_id) {
                        oscillating.insert(edge.from_fact_id.clone());
                    }
                }
            }
            let mut halted = dep.status;
            let mut halted_causes = dep.causes;
            for id in &oscillating {
                halted.insert(id.clone(), NodeStatus::NeedsRecheck);
                // Oscillation outranks every other degradation cause on the
                // SAME fact — the truth of the fact is not merely truncated,
                // it is unfixpointable.
                halted_causes
                    .entry(id.clone())
                    .and_modify(|cause| *cause = cause.merge(RecheckCause::NonConvergent))
                    .or_insert(RecheckCause::NonConvergent);
            }
            // Oscillating nodes are unverifiable, never corrected: they must
            // NOT be collapsed out of the row surface — a needs_recheck
            // belief stays inspectable under include_archived instead of
            // disappearing into a collapsed supersession shell.
            for id in &oscillating {
                corrected.remove(id);
            }
            break (halted, halted_causes, dep.stale_premises, round_contradicted, round_scoped_conflicted, true);
        }
        history.push((corrected.clone(), combined_contradicted.clone()));
        corrected = next;
        contradicted = round_edge_contradicted;
        combined_contradicted = round_contradicted;
        };
        non_convergent_any |= non_convergent;
        correction_rounds += rounds;

        // Dynamic dominance-layer uncertainty analysis. The converged round
        // state determines the LIVE layer structure of every singleton slot
        // an uncertain row participates in: corrected rows are conclusively
        // out, uncertain rows hold their layers provisionally. The exact
        // layer winning eval_depends's winner arrangement is the highest
        // layer with at least one non-uncertain member — layers strictly
        // below it can never win, layers strictly above it are entirely
        // uncertain. A dependent of that slot is unverifiable exactly when
        // some uncertain row could FLIP its premise resolution: an uncertain
        // same-value row while no healthy same-value carrier currently wins
        // (the restoration may or may not stand), or an uncertain
        // different-value row while a healthy carrier currently does (the
        // restoration may or may not be ejected). Same-value-with-carrier
        // and different-value-without-carrier rows cannot change the
        // outcome either way — the dependent keeps its conclusive status,
        // which is what preserves an honest `stale_dependency` instead of
        // blanketing multi-premise dependents into `needs_recheck`.
        if ctx.uncertain.is_empty() {
            break (round_status, round_causes, round_stale, round_contra, round_scoped, corrected);
        }
        uncertainty_rounds += 1;
        let is_healthy_carrier = |w: &str| -> bool {
            ctx.active_at(w)
                && !ctx.uncertain.contains(w)
                && !corrected.contains(w)
                && !round_contra.contains(w)
                && !temporal_conflicted.contains(w)
                && matches!(round_status.get(w).copied().unwrap_or(NodeStatus::Active), NodeStatus::Active)
        };
        let mut uncertain_slots: Vec<(&str, &str, &str, &str)> = Vec::new();
        {
            let mut seen = HashSet::new();
            for id in &ctx.uncertain {
                if let Some(fact) = ctx.facts.get(id) {
                    if fact.slot_cardinality == "single" && seen.insert(ctx.slot_key(fact)) {
                        uncertain_slots.push(ctx.slot_key(fact));
                    }
                }
            }
            uncertain_slots.sort_unstable();
        }
        let mut seeds: Vec<&str> = Vec::new();
        // Provenance channel: dependent -> the precedence-merged cause of
        // the uncertain rows whose resolution the dependent genuinely
        // hinges on. Only rows that actually fire the seed contribute —
        // unrelated uncertain rows in the slot never do.
        let mut seed_cause_map: HashMap<&str, RecheckCause> = HashMap::new();
        for slot_key in uncertain_slots {
            let (Some(dependents), Some(candidates)) =
                (singleton_dependents_by_slot.get(&slot_key), slot_candidates.get(&slot_key))
            else {
                continue;
            };
            // Live layers in descending dominance order, corrected rows
            // conclusively excluded. Scoped reads group rows of equal
            // dominance key (valid time, authority, scope exactness);
            // unscoped reads arrange one layer because the unscoped winner
            // set never narrows by dominance — every active row of the slot
            // co-wins (temporal supersession already ordered the timeline).
            let mut layers: Vec<Vec<&FactRow>> = Vec::new();
            for fact in candidates.iter().filter(|fact| !corrected.contains(&fact.fact_id)) {
                let dominated_new_layer = !scope.is_empty()
                    && layers.last().is_some_and(|layer: &Vec<&FactRow>| {
                        super::truth::dominance_key(layer[0], scope) != super::truth::dominance_key(fact, scope)
                    });
                if layers.is_empty() || dominated_new_layer {
                    layers.push(vec![fact]);
                } else {
                    layers.last_mut().expect("non-empty").push(fact);
                }
            }
            // The exact layer eval_depends's arrangement crowns: the first
            // whose non-uncertain subset is non-empty. When every live row
            // is uncertain no layer wins — inspect all of them.
            let win_layer = layers.iter().position(|layer| layer.iter().any(|fact| !ctx.uncertain.contains(fact.fact_id.as_str())));
            for &(from, edge) in dependents {
                if ctx.uncertain.contains(from) || corrected.contains(from) {
                    continue;
                }
                let Some(to_fact) = ctx.facts.get(edge.to_fact_id.as_str()) else { continue };
                let to_key = super::object_identity_key(to_fact.object_entity_id.as_deref(), &to_fact.object_text);
                let current_positive = win_layer.is_some_and(|k| {
                    // Winning-layer scan: count every crowned-layer member
                    // actually examined as a potential healthy same-value
                    // carrier (any() short-circuits, so count inside the
                    // predicate) alongside the uncertain-row checks below.
                    let mut scanned = 0usize;
                    let positive = layers[k].iter().any(|fact| {
                        scanned += 1;
                        !ctx.uncertain.contains(fact.fact_id.as_str())
                            && super::object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text) == to_key
                            && is_healthy_carrier(&fact.fact_id)
                    });
                    ctx.winner_candidates.set(ctx.winner_candidates.get() + scanned);
                    positive
                });
                let mut fire = false;
                let mut fire_cause: Option<RecheckCause> = None;
                for (layer_idx, layer) in layers.iter().enumerate() {
                    let relevant = match win_layer {
                        Some(k) => layer_idx <= k,
                        None => true,
                    };
                    if !relevant {
                        break;
                    }
                    for fact in layer {
                        if !ctx.uncertain.contains(fact.fact_id.as_str()) {
                            continue;
                        }
                        ctx.winner_candidates.set(ctx.winner_candidates.get() + 1);
                        let same_value =
                            super::object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text) == to_key;
                        // Only same-layer co-winners are insulated by a
                        // healthy same-value survivor in the winning layer:
                        // the restoration there is a best-of tie, so one
                        // conclusive carrier truly settles it. A strictly
                        // HIGHER layer row is never insulated — when it
                        // resolves degraded-but-not-corrected (stale,
                        // recheck, conflicted) it does not drop out of the
                        // arrangement, it DISPLACES the fallback layer and
                        // drags its degraded quality into the restoration,
                        // so the dependent's truth genuinely hinges on the
                        // uncertain row even when the values agree.
                        let higher_layer = win_layer.is_some_and(|k| layer_idx < k);
                        if (higher_layer && current_positive) || same_value != current_positive {
                            fire = true;
                            let row_cause = uncertain_causes
                                .get(fact.fact_id.as_str())
                                .copied()
                                .unwrap_or(RecheckCause::Premise);
                            fire_cause = Some(match fire_cause {
                                Some(existing) => existing.merge(row_cause),
                                None => row_cause,
                            });
                            break;
                        }
                    }
                    if fire {
                        break;
                    }
                }
                if fire {
                    seeds.push(from);
                    seed_cause_map.insert(from, fire_cause.unwrap_or(RecheckCause::Premise));
                }
            }
        }
        // Seed the unverifiable dependents into the uncertainty set, drain
        // the same BFS queue (each node pops at most once across all
        // drains, preserving the linear bound), and re-run the fixpoint
        // against the enlarged uncertainty set.
        seeds.sort_unstable();
        seeds.dedup();
        let mut seeded = false;
        for from in seeds {
            if ctx.uncertain.insert(from) {
                // The seed carries the merged cause of every uncertain row
                // its truth hinged on. Nodes already uncertain keep their
                // original provenance — the first edge that reached them is
                // their exact cause.
                let cause = seed_cause_map.get(from).copied().unwrap_or(RecheckCause::Premise);
                uncertain_causes.insert(from.to_string(), cause);
                queue.push_back(from);
                seeded = true;
            }
        }
        if !seeded {
            break (round_status, round_causes, round_stale, round_contra, round_scoped, corrected);
        }
        drain_uncertainty(&mut queue, &mut ctx.uncertain, &mut uncertain_causes, &affected_by, &mut uncertainty_edge_visits);
    };

    let mut status_overrides = HashMap::new();
    let mut recheck_causes: HashMap<String, RecheckCause> = HashMap::new();
    // Fail-closed override: every LOADED uncertain fact is unverifiable,
    // never active — regardless of what the ordinary rounds computed for it.
    for fact in facts {
        if ctx.uncertain.contains(fact.fact_id.as_str()) && ctx.active_at(&fact.fact_id) {
            status_overrides.insert(fact.fact_id.clone(), "needs_recheck".to_string());
            let cause = uncertain_causes.get(&fact.fact_id).copied().unwrap_or(RecheckCause::Premise);
            recheck_causes.insert(fact.fact_id.clone(), cause);
        }
    }
    for (fact_id, status) in final_status {
        if status != NodeStatus::Active {
            status_overrides.insert(fact_id.clone(), status.as_str().to_string());
        }
    }
    // Merge the fixpoint's own degradation causes with the uncertainty
    // provenance: precedence decides when both channels hit the same fact.
    for (fact_id, cause) in final_causes {
        recheck_causes
            .entry(fact_id)
            .and_modify(|existing| *existing = existing.merge(cause))
            .or_insert(cause);
    }

    EdgeEvaluation {
        status_overrides,
        contradicted: final_contradicted,
        scoped_conflicted: final_scoped_conflicted,
        corrected,
        stale_premises,
        non_convergent: non_convergent_any,
        depth_exceeded: depth_exceeded_any,
        breadth_exceeded: breadth_exceeded_any,
        uncertainty_edge_visits,
        effective_premise_resolutions: ctx.premise_resolutions.get(),
        winner_candidates_examined: ctx.winner_candidates.get(),
        correction_rounds,
        uncertainty_rounds,
        recheck_causes,
    }
}

/// Drop edges whose establishing revision is set but no longer eligible.
/// Borrowing edge-validity filter: the edge table snapshot is immutable
/// during evaluation, so neither evaluation nor diagnostics ever needs to
/// clone the row vector — validity is a predicate over borrowed rows.
/// Revision-eligibility of one edge: an edge carrying no revision is always
/// eligible; otherwise its revision must survive the caller-visible set.
pub(crate) fn edge_revision_eligible(edge: &FactEdgeRow, eligible: &HashMap<String, crate::store::RevisionMeta>) -> bool {
    edge.revision.is_empty() || eligible.contains_key(&edge.revision)
}

pub(crate) fn valid_edge_refs<'a>(
    edges: &'a [FactEdgeRow],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
) -> Vec<&'a FactEdgeRow> {
    edges
        .iter()
        .filter(|edge| edge_revision_eligible(edge, eligible))
        .collect()
}
