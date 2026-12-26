//! The single authoritative truth pipeline: assertion-provenance
//! projection, temporal slot resolution, edge-effect evaluation and visible
//! belief resolution, in exactly one canonical order shared by search,
//! entity profiles and explain. Nothing in this module is query-relevance
//! aware — truth is computed over complete logical slots before any display
//! projection, so no read surface can ever disagree about what is true.

use std::collections::{HashMap, HashSet};

use crate::store::{Store, StoreError};

use super::alerts::AlertPairCapture;
use super::*;

/// Truth-recomputed historical reign of one singleton row, including the
/// exact recomputed predecessor that opened it.
#[derive(Debug, Clone)]
pub struct SingletonReign {
    pub valid_from: String,
    pub valid_from_epoch: i64,
    pub valid_until: Option<String>,
    pub valid_until_epoch: Option<i64>,
    pub predecessor: Option<String>,
    /// Assertion-derived effective authority of this exact completed reign,
    /// restricted to interval openings visible at the read's as_of.
    pub authority: i64,
    /// Monotonic running-max authority steps inside this reign as
    /// `(valid_from display, valid_from epoch, running authority)`. Step
    /// boundaries preserve the historical point-in-time dominance tuple even
    /// though the reign itself is continuous.
    pub authority_steps: Vec<(String, i64, i64)>,
}

/// All truth-recomputed completed historical reigns of one singleton row.
pub type SingletonHistoricalReigns = HashMap<String, Vec<SingletonReign>>;

/// Typed internal vocabulary for durable belief statuses. The string wire
/// form is frozen — `as_str` is bit-identical to the historical literals and
/// `parse` is its exact inverse for these seven values — so truth resolution
/// can match on typed variants internally without any wire-visible change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum BeliefStatus {
    Active,
    Conflicted,
    Superseded,
    Retracted,
    Unsupported,
    NeedsRecheck,
    StaleDependency,
}

impl BeliefStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Conflicted => "conflicted",
            Self::Superseded => "superseded",
            Self::Retracted => "retracted",
            Self::Unsupported => "unsupported",
            Self::NeedsRecheck => "needs_recheck",
            Self::StaleDependency => "stale_dependency",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "conflicted" => Some(Self::Conflicted),
            "superseded" => Some(Self::Superseded),
            "retracted" => Some(Self::Retracted),
            "unsupported" => Some(Self::Unsupported),
            "needs_recheck" => Some(Self::NeedsRecheck),
            "stale_dependency" => Some(Self::StaleDependency),
            _ => None,
        }
    }
}

/// Typed lifecycle tier of a durable fact row; wire strings are the frozen
/// `staleness_tier` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LifecycleState {
    Hot,
    Archived,
}

impl LifecycleState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Hot => "hot",
            Self::Archived => "archived",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "hot" => Some(Self::Hot),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }
}

/// Typed fact-semantics classification; wire strings are the frozen
/// `fact_semantics` column values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum FactSemantics {
    State,
    Membership,
    Episode,
}

impl FactSemantics {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Membership => "membership",
            Self::Episode => "episode",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "state" => Some(Self::State),
            "membership" => Some(Self::Membership),
            "episode" => Some(Self::Episode),
            _ => None,
        }
    }
}

/// Typed edge vocabulary; wire strings are the frozen `edge_kind` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum EdgeKind {
    DependsOn,
    Corrects,
    Contradicts,
    RelatedTo,
}

impl EdgeKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::DependsOn => "depends_on",
            Self::Corrects => "corrects",
            Self::Contradicts => "contradicts",
            Self::RelatedTo => "related_to",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "depends_on" => Some(Self::DependsOn),
            "corrects" => Some(Self::Corrects),
            "contradicts" => Some(Self::Contradicts),
            "related_to" => Some(Self::RelatedTo),
            _ => None,
        }
    }
}

/// Completeness of one truth resolution. `Complete` means every traversal
/// finished inside its deterministic budget; the other variants record
/// which guard fired, without changing any resolution outcome — the
/// degraded statuses produced by the guards are the behavior, this enum
/// only makes them observable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolutionCompleteness {
    Complete,
    DepthExceeded,
    BreadthExceeded,
    NonConvergent,
}

impl ResolutionCompleteness {
    /// Worst-of merge with deterministic precedence
    /// `NonConvergent > BreadthExceeded > DepthExceeded > Complete`: the
    /// most degraded guard verdict of the whole read survives, so a
    /// non-convergent fixpoint is never masked by a later complete closure.
    pub(crate) fn merge(self, other: Self) -> Self {
        fn rank(c: ResolutionCompleteness) -> usize {
            match c {
                ResolutionCompleteness::Complete => 0,
                ResolutionCompleteness::DepthExceeded => 1,
                ResolutionCompleteness::BreadthExceeded => 2,
                ResolutionCompleteness::NonConvergent => 3,
            }
        }
        if rank(other) > rank(self) { other } else { self }
    }
}

/// Deterministic operation counts of one truth resolution. These are
/// observability counters only — they never influence resolution — and are
/// the regression oracle for quadratic read-path regressions:
/// `facts_loaded` counts fact rows entering resolution, `slot_members_processed`
/// counts member rows recomputed across all singleton slots.
/// Embeddings never appear here: they run
/// off-lock in `rank()`, outside truth resolution entirely.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ResolutionCounters {
    pub facts_loaded: usize,
    pub slot_members_processed: usize,
    pub uncertainty_edge_visits: usize,
    /// Measured edge-table scans across the whole read, computed as the
    /// store counter delta from before the snapshot load to the end of
    /// resolution — an accidental second `load_fact_edges` genuinely
    /// increments this to 2.
    pub edge_scans: usize,
    /// Edge rows the snapshot loaded.
    pub edge_rows_loaded: usize,
    /// Fact rows fed into truth resolution (closure slice or full table).
    pub truth_rows_loaded: usize,
    /// Measured full-resolver work: edges fed into `evaluate_edges` (the
    /// component slice on targeted reads, the full eligible table on
    /// full-table reads).
    pub component_edges_evaluated: usize,
    /// Effective premise resolutions performed across all fixpoint rounds.
    pub effective_premise_resolutions: usize,
    /// Winner candidates scanned inside premise resolution and the
    /// dominance-layer uncertainty analysis.
    pub winner_candidates_examined: usize,
    /// Total inner (corrected, contradicted) fixpoint iterations.
    pub correction_rounds: usize,
    /// Total outer dominance-layer uncertainty passes.
    pub uncertainty_rounds: usize,
    /// Diagnostic-only rows materialized from SQLite strictly after
    /// evaluation — explain's endpoint oracle preload. Never part of the
    /// truth slice. `preloaded` counts every row the preload SQL
    /// materialized; `consumed` counts how many of them landed inside the
    /// final target's 1-hop neighborhood (the rest belonged to edges of
    /// non-selected lookup candidates).
    pub diagnostic_rows_preloaded: usize,
    pub diagnostic_rows_consumed: usize,
    /// Total rows in the cached edge graph — the size of the global graph
    /// the read DIDN'T have to scan on a warm hit.
    pub cached_edge_rows: usize,
    /// Rows physically materialized into the cache on THIS read — the full
    /// graph size on a cold read, exactly 0 on a warm cache hit.
    pub edge_rows_materialized: usize,
    /// Exact `FactRow`s materialized from the initial target slots.
    pub initial_rows_materialized: usize,
    /// Nodes and slots the reachable-component discovery touched.
    pub component_nodes_discovered: usize,
    pub component_slots_discovered: usize,
    /// Per-node slot-resolution and member SQL queries issued inside the
    /// closure — structurally zero since discovery runs against the cached
    /// slot index; the regression tests pin them at zero.
    pub slot_lookup_queries: usize,
    pub slot_member_queries: usize,
    /// Slot-metadata index builds executed inside this read — 1 on a cold
    /// connected read, 0 on warm reads and on edge-free isolated explains.
    pub slot_metadata_scans: usize,
    /// Diagnostic edges explain examined for its endpoint report — the
    /// target's degree, never the global edge count.
    pub diagnostic_edges_examined: usize,
    /// Singleton timeline recomputation work — the linear-complexity
    /// regression pin. Intervals and winner entries are built exactly once
    /// per slot; participation lookups count index probes (one per member
    /// row), never winner-list scans.
    pub timeline_intervals_built: usize,
    pub timeline_winner_entries: usize,
    pub timeline_participation_lookups: usize,
}

/// The cached immutable fact-edge graph: the durable edge table plus a
/// prebuilt endpoint index, built once per content generation and shared
/// across every read until any mutation invalidates it. `by_endpoint` maps
/// every incident fact id to the indices of its edges, so targeted reads
/// discover their connected component in O(component) instead of scanning
/// the global edge table.
pub(crate) struct CachedEdgeGraph {
    /// The `store.cache_token()` generation this graph was built against —
    /// covers same-connection mutation generations AND cross-connection
    /// `PRAGMA data_version` advances.
    pub(crate) token: (u64, i64),
    pub rows: Vec<super::edges::FactEdgeRow>,
    /// fact id -> indices of every edge row incident to it (as source or
    /// target; self-loops index once).
    pub by_endpoint: HashMap<String, Vec<usize>>,
    /// LAZY slot metadata: built on first demand through `slot_index()` —
    /// never during cache construction. An isolated explain (edge-free
    /// fast path) and full-table search never pay the join at all, so the
    /// cold-cache cost of a connected read is exactly the reads that use
    /// it. Invalidated with the rest of the cache on every mutation.
    slot_index: std::sync::OnceLock<SlotMetadataIndex>,
}

/// The lazily-built slot metadata of every edge-incident logical slot:
/// lightweight member identity, cardinality, scope and object key only —
/// enough for slot-mate closure and potential-restoration edge discovery,
/// never a row payload. Loaded in ONE query on first demand, indexed for
/// O(1) member and same-value lookups.
pub(crate) struct SlotMetadataIndex {
    /// Logical slot of every edge-incident fact (and of every member of an
    /// edge-incident slot) — closure discovery resolves slot-mate expansion
    /// in memory, never per-node SQL.
    pub slot_by_fact: HashMap<String, FactSlot>,
    /// Lightweight members of every edge-incident logical slot, sorted by
    /// fact id.
    pub members_by_slot: HashMap<FactSlot, Vec<SlotMemberMeta>>,
    /// O(1) lookup of one fact's slot plus its index inside
    /// `members_by_slot[slot]` — no linear member scans.
    pub member_by_fact: HashMap<String, (FactSlot, usize)>,
    /// O(1) lookup of the singleton members of one logical slot carrying
    /// one object value: `(slot, object_key) -> member indices` — the
    /// potential-restoration candidate set, indexed instead of scanned.
    pub single_by_slot_value: HashMap<(FactSlot, String), Vec<usize>>,
}

/// The lightweight slot-member shape cached with the edge graph: exactly
/// the fields closure discovery and restoration-edge expansion consult.
#[derive(Clone)]
pub(crate) struct SlotMemberMeta {
    pub fact_id: String,
    pub is_single: bool,
    pub scope: String,
    pub object_key: String,
}

impl CachedEdgeGraph {
    fn build(token: (u64, i64), rows: Vec<super::edges::FactEdgeRow>) -> Self {
        let mut by_endpoint: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, edge) in rows.iter().enumerate() {
            by_endpoint.entry(edge.from_fact_id.clone()).or_default().push(idx);
            if edge.to_fact_id != edge.from_fact_id {
                by_endpoint.entry(edge.to_fact_id.clone()).or_default().push(idx);
            }
        }
        Self {
            token,
            rows,
            by_endpoint,
            slot_index: std::sync::OnceLock::new(),
        }
    }

    /// Peek at the already-built slot metadata index WITHOUT triggering
    /// the build — read paths that can fall back to direct SQL (the
    /// isolated-explain target lookup) consult the index only when it is
    /// free, never paying the join they are meant to skip.
    pub(crate) fn cached_slot_index(&self) -> Option<&SlotMetadataIndex> {
        self.slot_index.get()
    }

    /// The lazily-built slot metadata index, built on first demand in ONE
    /// single SQL query (the distinct endpoint slots of `fact_edges` joined
    /// back to the facts table) plus O(1) member and same-value indexes.
    /// Zero queries when the edge table is empty; concurrent racers build
    /// deterministic-identical content, so a lost race is harmless.
    pub(crate) fn slot_index(&self, store: &Store) -> Result<&SlotMetadataIndex, StoreError> {
        if let Some(index) = self.slot_index.get() {
            return Ok(index);
        }
        let built = self.build_slot_metadata(store)?;
        let _ = self.slot_index.set(built);
        Ok(self.slot_index.get().expect("slot metadata initialized"))
    }

    fn build_slot_metadata(&self, store: &Store) -> Result<SlotMetadataIndex, StoreError> {
        let mut index = SlotMetadataIndex {
            slot_by_fact: HashMap::new(),
            members_by_slot: HashMap::new(),
            member_by_fact: HashMap::new(),
            single_by_slot_value: HashMap::new(),
        };
        if self.rows.is_empty() {
            return Ok(index);
        }
        store.slot_metadata_scans.set(store.slot_metadata_scans.get() + 1);
        let mut stmt = store.conn.prepare(
            "SELECT f.fact_id, f.project, f.subject_entity_id, f.predicate, f.slot_cardinality, f.scope, f.object_entity_id, f.object_text
             FROM facts f
             JOIN (SELECT DISTINCT ff.project, ff.subject_entity_id, ff.predicate
                   FROM facts ff
                   WHERE ff.fact_id IN (SELECT from_fact_id FROM fact_edges
                                        UNION SELECT to_fact_id FROM fact_edges)) s
               ON f.project = s.project AND f.subject_entity_id = s.subject_entity_id AND f.predicate = s.predicate")?;
        let rows = stmt.query_map([], |row| {
            let entity_id: Option<String> = row.get(6)?;
            let object_text: String = row.get(7)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)? == "single",
                row.get::<_, String>(5).unwrap_or_default(),
                super::object_identity_key(entity_id.as_deref(), &object_text),
            ))
        })?;
        for row in rows {
            let (fact_id, project, subject, predicate, is_single, scope, object_key) = row?;
            let slot: FactSlot = (project, subject, predicate);
            index.slot_by_fact.insert(fact_id.clone(), slot.clone());
            index.members_by_slot.entry(slot).or_default().push(SlotMemberMeta {
                fact_id,
                is_single,
                scope,
                object_key,
            });
        }
        // The O(1) indexes: member positions within each slot, and the
        // same-value singleton candidate sets restoration discovery scans.
        for members in index.members_by_slot.values_mut() {
            members.sort_unstable_by(|a, b| a.fact_id.cmp(&b.fact_id));
        }
        for (slot, members) in &index.members_by_slot {
            for (position, member) in members.iter().enumerate() {
                index.member_by_fact.insert(member.fact_id.clone(), (slot.clone(), position));
                if member.is_single {
                    index.single_by_slot_value
                        .entry((slot.clone(), member.object_key.clone()))
                        .or_default()
                        .push(position);
                }
            }
        }
        Ok(index)
    }
}

/// Instrumented per-fact slot lookup: the exact slot coordinates of one
/// fact, counted in `store.slot_lookup_queries` so resolution counters
/// measure REAL SQL executions — a regression reintroducing per-node slot
/// lookups is directly observable instead of structurally invisible.
pub(crate) fn query_fact_slot(store: &Store, fact_id: &str) -> Result<Option<FactSlot>, StoreError> {
    store.slot_lookup_queries.set(store.slot_lookup_queries.get() + 1);
    let mut stmt = store
        .conn
        .prepare("SELECT project, subject_entity_id, predicate FROM facts WHERE fact_id = ?1")?;
    let rows = stmt.query_map([fact_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
    })?;
    let mut result = None;
    for row in rows {
        result = Some(row?);
    }
    Ok(result)
}

/// Instrumented per-slot member-id lookup, counted in
/// `store.slot_member_queries`. No production read path issues this query
/// shape any more — slot membership is cached metadata — so the counter is
/// a pure regression tripwire: anything reintroducing it is caught by the
/// deterministic zero-count guards.
#[cfg(test)]
pub(crate) fn query_slot_member_ids(store: &Store, slot: &FactSlot) -> Result<Vec<String>, StoreError> {
    store.slot_member_queries.set(store.slot_member_queries.get() + 1);
    let mut stmt = store
        .conn
        .prepare("SELECT fact_id FROM facts WHERE project = ?1 AND subject_entity_id = ?2 AND predicate = ?3")?;
    let rows = stmt.query_map(slot.clone(), |row| row.get::<_, String>(0))?;
    let mut ids = Vec::new();
    for row in rows {
        ids.push(row?);
    }
    Ok(ids)
}

/// A lightweight handle to the shared cached edge graph, loaded once per
/// read and shared by the slot closure, edge evaluation, alert pairing and
/// diagnostics. Cache hits clone one `Arc` — zero SQL scans, zero row
/// copies, zero index rebuilds; a miss scans the table once, builds the
/// endpoint index once, and caches it for the next read.
pub(crate) struct EdgeSnapshot {
    pub(crate) graph: std::sync::Arc<CachedEdgeGraph>,
    /// The store scan counter value BEFORE this snapshot's own scan: the
    /// delta measured at the end of resolution is the exact number of edge
    /// scans the whole read performed — zero for a cache hit, one for a
    /// cold or post-mutation read, two or more only when a second scan
    /// genuinely happened.
    scans_before: usize,
}

/// The revision-eligible edge view shared by closure and truth evaluation.
pub(crate) struct EligibleEdgeSnapshot<'a> {
    pub rows: Vec<&'a super::edges::FactEdgeRow>,
    scans_before: usize,
    total_rows: usize,
}

impl<'a> EligibleEdgeSnapshot<'a> {
    /// The component-narrowed eligible view for targeted reads: only the
    /// edges incident to the read's reachable component (pre-filtered to
    /// revision-eligible indices by the closure expansion), never the
    /// unrelated global graph.
    pub(crate) fn from_component(
        graph: &'a CachedEdgeGraph,
        component_edges: &[usize],
        scans_before: usize,
    ) -> Self {
        EligibleEdgeSnapshot {
            rows: component_edges.iter().map(|&idx| &graph.rows[idx]).collect(),
            scans_before,
            total_rows: graph.rows.len(),
        }
    }
}

impl EdgeSnapshot {
    pub(crate) fn load(store: &Store) -> Result<Self, StoreError> {
        let scans_before = store.edge_scans.get();
        let token = store.cache_token();
        let cached = store.edge_graph_cache.borrow();
        if let Some(graph) = cached.as_ref() {
            if graph.token == token {
                return Ok(Self { graph: std::sync::Arc::clone(graph), scans_before });
            }
        }
        drop(cached);
        let rows = super::edges::load_fact_edges(store)?;
        let graph = std::sync::Arc::new(CachedEdgeGraph::build(token, rows));
        *store.edge_graph_cache.borrow_mut() = Some(std::sync::Arc::clone(&graph));
        Ok(Self { graph, scans_before })
    }

    /// The edges incident to one fact in O(deg(fact)) through the prebuilt
    /// endpoint index — never a scan of the global edge table.
    pub(crate) fn incident<'a>(&'a self, fact_id: &str) -> impl Iterator<Item = &'a super::edges::FactEdgeRow> + 'a {
        self.graph
            .by_endpoint
            .get(fact_id)
            .into_iter()
            .flatten()
            .map(|&idx| &self.graph.rows[idx])
    }

    pub(crate) fn eligible(&self, eligible: &HashMap<String, crate::store::RevisionMeta>) -> EligibleEdgeSnapshot<'_> {
        EligibleEdgeSnapshot {
            rows: super::edges::valid_edge_refs(&self.graph.rows, eligible),
            scans_before: self.scans_before,
            total_rows: self.graph.rows.len(),
        }
    }

    /// The scan-counter baseline of this snapshot, exposed for
    /// component-narrowed eligible views that must measure scans against
    /// the same baseline.
    pub(crate) fn scans_before(&self) -> usize {
        self.scans_before
    }
}

/// The output of the single authoritative truth pipeline: effective beliefs
/// plus every intermediate artifact consumers legitimately need (assertion
/// readout, owner retractions, alert pairs), with resolution observability.
/// Consumers must not re-run any pipeline step themselves — that is what
/// guarantees search, profiles and explain can never disagree.
pub(crate) struct ResolvedTruth {
    pub beliefs: Vec<EffectiveBelief>,
    pub readout: AssertionReadout,
    pub alert_pairs: Vec<AlertPairCapture>,
    /// Facts whose status was `conflicted` immediately after temporal
    /// assertion projection — BEFORE edge evaluation. Membership here is the
    /// authoritative proof that the conflict is temporal in origin; edge-only
    /// conflicts never appear in this set.
    pub temporal_conflicted_facts: HashSet<String>,
    /// The exact `corrected` set produced by edge evaluation — facts with an
    /// effectively-active incoming correction. Dead premises, retracted or
    /// out-of-scope corrections never enter this set.
    pub corrected_facts: HashSet<String>,
    /// The exact `contradicted` set produced by edge evaluation — endpoints
    /// of effective `contradicts` edges AND members of effective
    /// mutual-correction cycles.
    pub edge_contradicted_facts: HashSet<String>,
    /// Exact per-fact `needs_recheck` degradation causes — truncated-depth,
    /// truncated-breadth, non-convergent or premise-shaped — so diagnostics
    /// never derive one fact's reason from another fact's budget exhaustion.
    pub recheck_causes: HashMap<String, super::edges::RecheckCause>,
    /// Singleton-successor closure provenance captured during projection —
    /// before any edge correction collapses windows — keyed by fact_id with
    /// the exact epoch the successor opened.
    pub singleton_superseded_at: HashMap<String, i64>,
    /// All truth-recomputed completed historical reigns per singleton row —
    /// the exact map the projection captured, moved here with the same
    /// hand-off discipline as `singleton_superseded_at`.
    pub singleton_historical_reigns: SingletonHistoricalReigns,
    /// Truth-recomputed succession provenance for the active/containing
    /// singleton reign — same hand-off discipline as the reigns map.
    pub singleton_active_predecessors: HashMap<String, Option<String>>,
    /// Monotonic running-max authority steps for the active/containing
    /// singleton reign of each fact, keyed by fact_id and clipped at as_of.
    pub singleton_active_authority_steps: HashMap<String, Vec<(String, i64, i64)>>,
    /// Canonical singleton winner -> every durable row coalesced into that
    /// winner across a revoked intermediate. The vector always contains the
    /// canonical winner first and is used only for evidence attribution.
    pub singleton_coalesced_facts: HashMap<String, Vec<String>>,
    /// Resolution observability: surfaced by the explain diagnostics and
    /// asserted by the deterministic scale and work-counter regression tests.
    pub completeness: ResolutionCompleteness,
    pub counters: ResolutionCounters,
}

/// One effective belief row as an INDEX into the post-resolution fact
/// slice the caller already owns. Indexing releases the mutable borrow of
/// the fact slice exactly like the previous owned clone did — consumers may
/// freely use the post-mutation slice alongside the beliefs — but copies
/// neither the row nor its embedding buffers.
#[derive(Debug, Clone)]
pub(crate) struct EffectiveBelief {
    pub fact_idx: usize,
    pub tags: Vec<String>,
    pub citations: Vec<String>,
    pub asserted_at: String,
}

/// Send-safe owned snapshot of every SQL input truth resolution needs,
/// acquired in one batch under the store lock. Resolution proper
/// (`resolve_truth_from_snapshot`) is then pure in-memory computation with
/// zero `Store` access, so HTTP handlers can release `Mutex<Store>` before
/// the expensive fixpoint work. The loader replicates the exact conditional
/// structure of the historical inline loads — group/citation loads happen
/// only when assertions exist — so SQL query counts are bit-identical.
pub(crate) struct TruthSqlSnapshot {
    pub retractions: HashSet<String>,
    pub assertions: HashMap<String, Vec<AssertionRow>>,
    pub support_groups: HashMap<String, Vec<GroupRow>>,
    pub citation_keys: HashSet<(String, String)>,
}

impl TruthSqlSnapshot {
    /// The structurally empty snapshot: zero rows, zero queries — used when a
    /// caller proves up front that no rows will ever be projected from it.
    pub(crate) fn empty() -> Self {
        TruthSqlSnapshot {
            retractions: HashSet::new(),
            assertions: HashMap::new(),
            support_groups: HashMap::new(),
            citation_keys: HashSet::new(),
        }
    }

    pub(crate) fn load(
        store: &Store,
        fact_ids: &[String],
    ) -> Result<Self, StoreError> {
        let retractions = super::feedback::load_retractions(store)?;
        let assertions = assertions_by_fact(store, fact_ids)?;
        let mut support_groups: HashMap<String, Vec<GroupRow>> = HashMap::new();
        let mut citation_keys: HashSet<(String, String)> = HashSet::new();
        if !assertions.is_empty() {
            let all_assertion_ids: Vec<String> = assertions
                .values()
                .flatten()
                .map(|a| a.assertion_id.clone())
                .collect();
            support_groups = support_groups_by_assertion(store, &all_assertion_ids)?;
            let passage_ids: Vec<String> = support_groups
                .values()
                .flatten()
                .map(|(_, passage, _, _)| passage.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            citation_keys = existing_citation_keys(store, &passage_ids)?;
        }
        Ok(Self { retractions, assertions, support_groups, citation_keys })
    }
}

/// The one canonical truth-resolution entry point, internally enforcing the
/// exact pipeline order `load_retractions` (inside projection) →
/// `project_assertion_state` → `evaluate_and_apply_edges` →
/// `resolve_visible_beliefs`. Input rows must cover COMPLETE logical slots
/// as documented on `resolve_visible_beliefs`; rows are mutated in place to
/// their effective state exactly as before this consolidation.
#[cfg(test)]
pub(crate) fn resolve_truth(
    store: &Store,
    facts: &mut [FactRow],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    as_of_epoch: i64,
    scope: &str,
    snapshot: &EdgeSnapshot,
) -> Result<ResolvedTruth, StoreError> {
    resolve_truth_with_closure(store, facts, eligible, as_of_epoch, scope, &snapshot.eligible(eligible), &ClosureArtifacts::complete())
}

/// The closure artifacts a targeted read carries into truth resolution:
/// how completely the closure materialized, plus the fail-closed surface of
/// neighbors whose truth contribution is genuinely missing. Bundled as one
/// parameter because they are always produced together by
/// `expand_slots_with_edge_closure` — or empty together for full-table reads.
pub(crate) struct ClosureArtifacts {
    pub completeness: ResolutionCompleteness,
    pub unloaded_neighbors: HashSet<String>,
    /// Exact rejection cause per unloaded neighbor — depth-truncated versus
    /// breadth-truncated — so per-fact degradation provenance survives the
    /// off-lock boundary without re-derivation.
    pub unloaded_causes: HashMap<String, super::edges::RecheckCause>,
    /// Measured closure work for the observability counters.
    pub measurements: ClosureMeasurements,
}

impl ClosureArtifacts {
    /// Full-table resolution sees the whole graph by construction: nothing
    /// is truncated and nothing is missing.
    pub(crate) fn complete() -> Self {
        Self {
            completeness: ResolutionCompleteness::Complete,
            unloaded_neighbors: HashSet::new(),
            unloaded_causes: HashMap::new(),
            measurements: ClosureMeasurements::default(),
        }
    }
}

/// `resolve_truth` for closure-narrowed reads: the
/// completeness of the slot-closure materialization merges into the truth
/// verdict worst-first, so a depth/breadth-truncated closure is observable
/// on the same surface as a non-convergent fixpoint.
#[cfg(test)]
pub(crate) fn resolve_truth_with_closure(
    store: &Store,
    facts: &mut [FactRow],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    as_of_epoch: i64,
    scope: &str,
    snapshot: &EligibleEdgeSnapshot<'_>,
    closure: &ClosureArtifacts,
) -> Result<ResolvedTruth, StoreError> {
    let all_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
    let sql_snapshot = TruthSqlSnapshot::load(store, &all_ids)?;
    let scans_after_sql = store.edge_scans.get();
    resolve_truth_from_snapshot_parts(&sql_snapshot, facts, eligible, as_of_epoch, scope, snapshot, closure, scans_after_sql)
}

/// Pure off-lock composition of the truth pipeline over a pre-acquired SQL
/// snapshot: `project_assertion_state` → `evaluate_and_apply_edges` →
/// `resolve_visible_beliefs` with zero `Store` access. Bit-identical to the
/// synchronous `resolve_truth_with_closure` — the only difference is WHEN
/// the store lock is held (snapshot load) versus released (resolution).
/// `scans_after_sql` is the store's edge-scan counter captured at the end of
/// the SQL phase; because no resolution step performs SQL, the value is
/// exactly what the historical mid-resolution read observed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_truth_from_snapshot_parts(
    sql_snapshot: &TruthSqlSnapshot,
    facts: &mut [FactRow],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    as_of_epoch: i64,
    scope: &str,
    snapshot: &EligibleEdgeSnapshot<'_>,
    closure: &ClosureArtifacts,
    scans_after_sql: usize,
) -> Result<ResolvedTruth, StoreError> {
    let closure_completeness = closure.completeness;
    let unloaded_neighbors = &closure.unloaded_neighbors;
    let mut counters = ResolutionCounters {
        facts_loaded: facts.len(),
        truth_rows_loaded: facts.len(),
        ..ResolutionCounters::default()
    };
    let incident_edge_facts: HashSet<String> = snapshot
        .rows
        .iter()
        .filter(|edge| {
            matches!(edge.edge_type.as_str(), "depends_on" | "corrects" | "contradicts")
                && super::edges::edge_revision_eligible(edge, eligible)
        })
        .flat_map(|edge| [edge.from_fact_id.clone(), edge.to_fact_id.clone()])
        .collect();
    let mut readout = projection_from_snapshot(sql_snapshot, facts, eligible, as_of_epoch, &incident_edge_facts, &mut counters);
    // Snapshot the temporal-conflict set BEFORE edge evaluation mutates
    // statuses: only projection can mark a fact conflicted for temporal
    // reasons, so this set is the exact boundary between temporal and
    // edge-derived conflicts downstream diagnostics rely on.
    let temporal_conflicted_facts: HashSet<String> = facts.iter()
        .filter(|fact| fact.status == BeliefStatus::Conflicted.as_str())
        .map(|fact| fact.fact_id.clone())
        .collect();
    let uncertainty = ClosureUncertainty {
        unloaded_neighbors,
        unloaded_causes: &closure.unloaded_causes,
    };
    let application = evaluate_and_apply_edges(facts, as_of_epoch, &readout, scope, &snapshot.rows, &uncertainty)?;
    counters.edge_scans = scans_after_sql.saturating_sub(snapshot.scans_before);
    counters.edge_rows_loaded = snapshot.total_rows;
    counters.cached_edge_rows = snapshot.total_rows;
    counters.edge_rows_materialized = if counters.edge_scans > 0 { snapshot.total_rows } else { 0 };
    counters.initial_rows_materialized = closure.measurements.initial_rows_materialized;
    counters.component_nodes_discovered = closure.measurements.component_nodes_discovered;
    counters.component_slots_discovered = closure.measurements.component_slots_discovered;
    counters.slot_lookup_queries = closure.measurements.slot_lookup_queries;
    counters.slot_member_queries = closure.measurements.slot_member_queries;
    counters.slot_metadata_scans = closure.measurements.slot_metadata_scans;
    counters.uncertainty_edge_visits = application.uncertainty_edge_visits;
    counters.component_edges_evaluated = snapshot.rows.len();
    counters.effective_premise_resolutions = application.effective_premise_resolutions;
    counters.winner_candidates_examined = application.winner_candidates_examined;
    counters.correction_rounds = application.correction_rounds;
    counters.uncertainty_rounds = application.uncertainty_rounds;
    let beliefs: Vec<EffectiveBelief> = resolve_visible_beliefs(facts, eligible, as_of_epoch, scope, &readout)?
        .into_iter()
        .map(|row| EffectiveBelief {
            fact_idx: row.fact_idx,
            tags: row.tags,
            citations: row.citations,
            asserted_at: row.asserted_at,
        })
        .collect();
    // Move the successor-closure provenance OUT of the readout rather than
    // cloning it: resolution is its single consumer hand-off point, and the
    // readout never reads it again.
    let singleton_superseded_at = std::mem::take(&mut readout.singleton_superseded_at);
    let singleton_historical_reigns = std::mem::take(&mut readout.singleton_historical_reigns);
    let singleton_active_predecessors = std::mem::take(&mut readout.singleton_active_predecessors);
    let singleton_active_authority_steps = std::mem::take(&mut readout.singleton_active_authority_steps);
    let singleton_coalesced_facts = std::mem::take(&mut readout.singleton_coalesced_facts);
    Ok(ResolvedTruth {
        beliefs,
        readout,
        alert_pairs: application.pairs,
        temporal_conflicted_facts,
        corrected_facts: application.corrected,
        edge_contradicted_facts: application.contradicted,
        recheck_causes: application.recheck_causes,
        singleton_superseded_at,
        singleton_historical_reigns,
        singleton_active_predecessors,
        singleton_active_authority_steps,
        singleton_coalesced_facts,
        completeness: closure_completeness
            .merge(if application.non_convergent {
                ResolutionCompleteness::NonConvergent
            } else {
                ResolutionCompleteness::Complete
            })
            .merge(if application.depth_exceeded {
                ResolutionCompleteness::DepthExceeded
            } else {
                ResolutionCompleteness::Complete
            })
            .merge(if application.breadth_exceeded {
                ResolutionCompleteness::BreadthExceeded
            } else {
                ResolutionCompleteness::Complete
            }),
        counters,
    })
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
    /// Position of this fact inside the resolution input slice.
    pub fact_idx: usize,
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
/// assertions. Every fact is unconditionally assertion-backed and governed
/// entirely by its assertion rows.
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

/// Collect the complete conjunctive support groups of one assertion: a
/// group is complete only when it is non-empty, retains its write-time
/// cardinality `group_size`, and every span's revision satisfies `rev_ok`
/// and still has its citation row. Rows arrive ordered by (assertion, group,
/// passage) from SQL, so grouping is a linear scan.
fn complete_groups<'a>(
    rows: &'a [GroupRow],
    citation_keys: &HashSet<(String, String)>,
    rev_ok: &impl Fn(&str) -> bool,
) -> Vec<Vec<(&'a str, &'a str)>> {
    let mut order: Vec<&'a str> = Vec::new();
    let mut grouped: HashMap<&'a str, Vec<(&'a str, &'a str)>> = HashMap::new();
    let mut expected_sizes: HashMap<&'a str, i64> = HashMap::new();
    for (group, passage, revision, group_size) in rows {
        if !grouped.contains_key(group.as_str()) {
            order.push(group.as_str());
        }
        expected_sizes.entry(group.as_str()).or_insert(*group_size);
        grouped.entry(group.as_str()).or_default().push((passage.as_str(), revision.as_str()));
    }
    let mut out = Vec::new();
    for key in order {
        let spans = &grouped[key];
        let expected = expected_sizes.get(key).copied().unwrap_or(1).max(1) as usize;
        let complete = !spans.is_empty()
            && spans.len() == expected
            && spans.iter().all(|(passage, revision)| {
                rev_ok(revision)
                    && citation_keys.contains(&(passage.to_string(), crate::citation::token_for(passage)))
            });
        if complete {
            out.push(spans.clone());
        }
    }
    out
}

/// Evaluate assertion evidentiary force: an assertion is eligible iff at
/// least one of its conjunctive support groups is COMPLETE — every span in
/// the group backed by a caller-eligible, non-revoked revision with an
/// existing citation row. Withdrawing any single span kills its group; the
/// assertion survives iff another group remains complete. Returns each
/// eligible assertion with the deduplicated passage/revision backing of its
/// complete groups, in deterministic order.
fn eligible_assertions<'a>(
    assertions: &'a [AssertionRow],
    groups: &HashMap<String, Vec<GroupRow>>,
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    citation_keys: &HashSet<(String, String)>,
) -> Vec<EligibleAssertion<'a>> {
    let rev_ok = |rev: &str| eligible.contains_key(rev);
    let mut out = Vec::new();
    for assertion in assertions {
        let Some(rows) = groups.get(&assertion.assertion_id) else { continue };
        let mut backing: Vec<(String, String)> = Vec::new();
        for spans in complete_groups(rows, citation_keys, &rev_ok) {
            for (passage, revision) in spans {
                let pair = (passage.to_string(), revision.to_string());
                if !backing.contains(&pair) {
                    backing.push(pair);
                }
            }
        }
        if !backing.is_empty() {
            out.push((assertion, backing));
        }
    }
    out
}

/// Openable backing pairs for one fact restricted to one temporal horizon
/// and, optionally, the exact singleton interval being emitted. The group
/// semantics are the readout's own fail-closed conjunctive rule — a group is
/// evidentiary only when every originally written span survives, satisfies
/// `rev_ok`, and still has its citation row — but the filter is parametric
/// in the emitted interval so a re-entered timeline can never attribute
/// evidence from another reign.
pub(crate) fn complete_openable_backing(
    sql: &TruthSqlSnapshot,
    fact_ids: &[&str],
    as_of_epoch: i64,
    interval: Option<(i64, Option<i64>)>,
    rev_ok: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    let mut backing: Vec<(String, String)> = Vec::new();
    for fact_id in fact_ids {
        if sql.retractions.contains(*fact_id) {
            continue;
        }
        let Some(assertions) = sql.assertions.get(*fact_id) else { continue };
        for assertion in assertions {
            if assertion.valid_from_epoch > as_of_epoch {
                continue;
            }
            if let Some((start, end)) = interval {
                if assertion.valid_from_epoch < start || end.is_some_and(|e| assertion.valid_from_epoch >= e) {
                    continue;
                }
            }
            let Some(rows) = sql.support_groups.get(&assertion.assertion_id) else { continue };
            for spans in complete_groups(rows, &sql.citation_keys, &rev_ok) {
                for (passage, revision) in spans {
                    let pair = (passage.to_string(), revision.to_string());
                    if !backing.contains(&pair) {
                        backing.push(pair);
                    }
                }
            }
        }
    }
    backing
}

/// Per-group revision lists for every conjunctive support group of `fact_id`
/// that was complete at `as_of_epoch` under `rev_ok`. Preserves group
/// boundaries so diff removal classification can diagnose why each
/// previously complete group broke.
pub(crate) fn complete_support_groups(
    sql: &TruthSqlSnapshot,
    fact_ids: &[&str],
    as_of_epoch: i64,
    rev_ok: impl Fn(&str) -> bool,
) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for fact_id in fact_ids {
        let Some(assertions) = sql.assertions.get(*fact_id) else { continue };
        for assertion in assertions {
            if assertion.valid_from_epoch > as_of_epoch {
                continue;
            }
            let Some(rows) = sql.support_groups.get(&assertion.assertion_id) else { continue };
            for spans in complete_groups(rows, &sql.citation_keys, &rev_ok) {
                out.push(spans.into_iter().map(|(_, revision)| revision.to_string()).collect());
            }
        }
    }
    out
}

/// Deterministic work counters for one singleton-slot timeline
/// recomputation — the linear-complexity regression pin. `intervals_built`
/// and `winner_entries` measure the timeline construction exactly once per
/// slot; `participation_lookups` counts index probes (one per member row),
/// never interval scans.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SingletonTimelineWork {
    pub intervals_built: usize,
    pub winner_entries: usize,
    pub participation_lookups: usize,
}

/// Recompute the valid-time singleton timeline over eligible assertions in
/// one claim slot and rewrite the participating fact rows IN PLACE with the
/// derived effective state. Insertion order is irrelevant by construction:
/// only assertion valid time, authority and object identity decide. Interval
/// and conflict structure fall out of the same rules as the write-time
/// timeline, so in-order stores observe no behavior change while
/// out-of-order evidence converges on the identical projection.
pub(crate) struct SingletonRecomputeOut<'a> {
    pub superseded_at: &'a mut HashMap<String, i64>,
    pub historical_reigns: &'a mut SingletonHistoricalReigns,
    pub active_predecessors: &'a mut HashMap<String, Option<String>>,
    pub active_authority_steps: &'a mut HashMap<String, Vec<(String, i64, i64)>>,
    pub coalesced_fact_ids: &'a mut HashMap<String, Vec<String>>,
}

type ActiveSingletonRun = Option<(usize, usize, Option<String>, Vec<(String, i64, i64)>)>;

pub(crate) fn recompute_singleton_slot(
    facts: &mut [FactRow],
    members: &[usize],
    eligible_map: &HashMap<String, Vec<EligibleAssertion<'_>>>,
    as_of_epoch: i64,
    incident_edge_facts: &HashSet<String>,
    out: &mut SingletonRecomputeOut<'_>,
) -> SingletonTimelineWork {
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
        }
    }
    entries.sort();
    entries.dedup();
    if entries.is_empty() {
        return SingletonTimelineWork::default();
    }
    // Group by epoch: winning object identities are the max-authority
    // assertions at that instant, deduplicated by object identity.
    struct Interval {
        epoch: i64,
        valid_from: String,
        until_epoch: Option<i64>,
        until_valid_from: Option<String>,
        max_auth: i64,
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
            max_auth,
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
    // A revoked intermediate successor disappears before this recomputation,
    // leaving adjacent intervals that assert the same object through distinct
    // durable rows. Edge-free rows are pure reconfirmations of one semantic
    // reign, so canonicalize them onto the earliest winner before building
    // participation runs. Edge-bearing rows deliberately remain distinct:
    // dependency and correction identity is attached to durable fact IDs.
    for i in 1..intervals.len() {
        if conflicted[i - 1] || conflicted[i] || intervals[i - 1].winners.len() != 1 || intervals[i].winners.len() != 1 {
            continue;
        }
        let (prev_obj, prev_fid) = intervals[i - 1].winners[0].clone();
        let (cur_obj, cur_fid) = intervals[i].winners[0].clone();
        if prev_obj != cur_obj
            || prev_fid == cur_fid
            || incident_edge_facts.contains(&prev_fid)
            || incident_edge_facts.contains(&cur_fid)
        {
            continue;
        }
        intervals[i].winners[0].1 = prev_fid.clone();
        let family = out.coalesced_fact_ids.entry(prev_fid.clone()).or_default();
        if !family.contains(&prev_fid) {
            family.push(prev_fid.clone());
        }
        if !family.contains(&cur_fid) {
            family.push(cur_fid);
        }
    }
    // ONE linear participation index over the whole timeline —
    // O(sum(winners.len())) to build, then every per-row question below is a
    // hash probe plus binary search over the row's own participation list.
    // The winner scan this replaces was quadratic on long singleton
    // histories (every row scanning every interval).
    let mut member_participations: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
    let mut winner_entries = 0usize;
    for (i, iv) in intervals.iter().enumerate() {
        for (obj_key, fid) in &iv.winners {
            winner_entries += 1;
            member_participations
                .entry((fid.as_str(), obj_key.as_str()))
                .or_default()
                .push(i);
        }
    }
    let mut participation_lookups = 0usize;
    for &member in members {
        let fact = &mut facts[member];
        let object_key = object_identity_key(fact.object_entity_id.as_deref(), &fact.object_text);
        // The row's own sorted-ascending participation list — empty when the
        // row never wins any interval (permanently outranked).
        let parts: &[usize] = member_participations
            .get(&(fact.fact_id.as_str(), object_key.as_str()))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        participation_lookups += 1;
        let collapse = |fact: &mut FactRow| {
            fact.valid_until = Some(fact.valid_from.clone());
            fact.valid_until_epoch = Some(fact.valid_from_epoch);
            fact.status = "superseded".to_string();
        };
        // Provenance scan shared by both collapse paths: participations
        // opening after as_of cannot close anything the read observes.
        // `parts` is ascending and interval epochs ascend with their index,
        // so the cutoff is one binary partition over the row's own
        // participations. The cutoff is ONLY collapse provenance — the chain
        // partition itself spans the full immutable future, because an
        // unbroken reconfirmation after as_of is part of the containing
        // reign rather than a successor that closes it.
        let cut = parts.partition_point(|&i| intervals[i].epoch <= as_of_epoch);
        // Partition ALL participations into maximal consecutive
        // non-conflicted runs. Conflicted intervals are hard boundaries in
        // both directions (the conflicted interval itself is included), the
        // exact chain-boundary rule the pointwise projection has always
        // used. Every completed run before the containing run is history —
        // including earlier reigns of the SAME durable row when retroactive
        // evidence splits a reconfirmed lineage apart — while purely future
        // disjoint reigns never emit into this read.
        let mut runs: Vec<(usize, usize)> = Vec::new();
        if !parts.is_empty() {
            let mut first_pos = 0usize;
            for pos in 1..parts.len() {
                let consecutive = parts[pos] == parts[pos - 1] + 1
                    && !conflicted[parts[pos]]
                    && !conflicted[parts[pos - 1]];
                if !consecutive {
                    runs.push((first_pos, pos - 1));
                    first_pos = pos;
                }
            }
            runs.push((first_pos, parts.len() - 1));
        }
        let center_pos = containing.and_then(|center| parts.binary_search(&center).ok());
        let mut active_run: ActiveSingletonRun = None;
        for &(first_pos, last_pos) in &runs {
            let first = parts[first_pos];
            let last = parts[last_pos];
            if intervals[first].epoch > as_of_epoch {
                continue;
            }
            let predecessor = (first > 0 && intervals[first - 1].winners.len() == 1)
                .then(|| intervals[first - 1].winners[0].1.clone());
            let mut running = intervals[first].max_auth;
            let mut authority_steps = vec![(intervals[first].valid_from.clone(), intervals[first].epoch, running)];
            for &p in parts[first_pos..=last_pos].iter().skip(1) {
                if intervals[p].epoch > as_of_epoch {
                    continue;
                }
                if intervals[p].max_auth > running {
                    running = intervals[p].max_auth;
                    authority_steps.push((intervals[p].valid_from.clone(), intervals[p].epoch, running));
                }
            }
            let effective_authority = running;
            if center_pos.is_some_and(|pos| (first_pos..=last_pos).contains(&pos)) {
                active_run = Some((first, last, predecessor, authority_steps));
            } else {
                out.historical_reigns.entry(fact.fact_id.clone()).or_default().push(SingletonReign {
                    valid_from: intervals[first].valid_from.clone(),
                    valid_from_epoch: intervals[first].epoch,
                    valid_until: intervals[last].until_valid_from.clone(),
                    valid_until_epoch: intervals[last].until_epoch,
                    predecessor,
                    authority: effective_authority,
                    authority_steps,
                });
            }
        }
        if let Some((first, last, predecessor, authority_steps)) = active_run {
            let effective_authority = authority_steps.last().map(|(_, _, authority)| *authority).unwrap_or(fact.authority);
            out.active_predecessors.insert(fact.fact_id.clone(), predecessor);
            out.active_authority_steps.insert(fact.fact_id.clone(), authority_steps);
            fact.authority = effective_authority;
            fact.valid_from = intervals[first].valid_from.clone();
            fact.valid_from_epoch = intervals[first].epoch;
            fact.valid_until = intervals[last].until_valid_from.clone();
            fact.valid_until_epoch = intervals[last].until_epoch;
            // The chain-end boundary is a successor opening in this exact claim
            // lane by construction: epochs only exist because an eligible
            // non-retracted singleton assertion opened there.
            if let Some(succ_epoch) = intervals[last].until_epoch {
                out.superseded_at.insert(fact.fact_id.clone(), succ_epoch);
            }
            let center = containing.expect("an active run implies a containing interval");
            fact.status = if conflicted[center] {
                "conflicted".to_string()
            } else if intervals[last].until_epoch.is_some() {
                "superseded".to_string()
            } else {
                "active".to_string()
            };
            continue;
        }
        if cut > 0 {
            let last_part = parts[cut - 1];
            if let Some(succ_epoch) = intervals[last_part].until_epoch {
                out.superseded_at.insert(fact.fact_id.clone(), succ_epoch);
            }
        }
        collapse(fact);
    }
    SingletonTimelineWork {
        intervals_built: intervals.len(),
        winner_entries,
        participation_lookups,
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
    /// Surviving-assertion object projection (S1): when every surviving
    /// eligible assertion agrees on measurement identity (or shares one
    /// object text outright), the object text the SURVIVING evidence
    /// actually grounds — so a pre-fix legacy row merged from "1 mW" and
    /// "1 MW" projects "1 MW" exactly once the milliwatt assertion is
    /// revoked, matching the cited passage.
    pub projected_object_text: Option<String>,
    /// True when ≥ 2 currently surviving eligible assertions carry
    /// measurement identities that disagree on one merged row — the row is
    /// ambiguous evidence and must fail aggregations closed.
    pub measurement_ambiguous: bool,
}

/// Assertion-backed truth maintenance entry point (M3.6-C). For every fact
/// carrying assertion rows this recomputes evidentiary force from complete
/// conjunctive support groups of caller-eligible assertions and rewrites the
/// row's temporal/status fields IN PLACE with the deterministic effective
/// state — singleton slots by cross-row valid-time timeline, memberships and
/// episodes by earliest eligible onset — making the visible projection
/// insertion-order independent by construction. The caller passes
/// the same `eligible` revision map it will use for belief resolution, so
/// projection and resolution can never disagree about evidentiary force.
#[cfg(test)]
pub(crate) fn project_assertion_state(
    store: &Store,
    facts: &mut [FactRow],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    as_of_epoch: i64,
) -> Result<AssertionReadout, StoreError> {
    let all_ids: Vec<String> = facts.iter().map(|f| f.fact_id.clone()).collect();
    let snap = TruthSqlSnapshot::load(store, &all_ids)?;
    Ok(projection_from_snapshot(&snap, facts, eligible, as_of_epoch, &HashSet::new(), &mut ResolutionCounters::default()))
}

/// Off-lock projection over a pre-acquired snapshot — explain's diagnostic
/// endpoint oracle. Zero `Store` access; the readout is exactly what
/// `project_assertion_state` would have produced over the same rows.
pub(crate) fn project_assertion_state_from_snapshot(
    snap: &TruthSqlSnapshot,
    facts: &mut [FactRow],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    as_of_epoch: i64,
) -> AssertionReadout {
    projection_from_snapshot(snap, facts, eligible, as_of_epoch, &HashSet::new(), &mut ResolutionCounters::default())
}

/// Pure in-memory projection phase: every SQL input arrives inside the
/// snapshot, so this runs with zero `Store` access — the off-lock half of
/// the two-phase truth pipeline.
fn projection_from_snapshot(
    snap: &TruthSqlSnapshot,
    facts: &mut [FactRow],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    as_of_epoch: i64,
    incident_edge_facts: &HashSet<String>,
    counters: &mut ResolutionCounters,
) -> AssertionReadout {
    let mut readout = AssertionReadout {
        retractions: snap.retractions.clone(),
        ..AssertionReadout::default()
    };
    let assertions_map = &snap.assertions;
    if assertions_map.is_empty() {
        return readout;
    }
    let group_rows = &snap.support_groups;
    let citation_keys = &snap.citation_keys;

    // Per-fact eligible assertion lists with their complete-group backing.
    // Owner-retracted facts have no eligible assertions at all: the
    // withdrawal precedes projection, so a retracted belief can never win
    // its slot, sponsor a dependent or anchor an alert pair, and revoking
    // the retraction's shadow is what lets superseded history heal back.
    let mut eligible_map: HashMap<String, Vec<EligibleAssertion<'_>>> = HashMap::new();
    for (fact_id, assertions) in assertions_map.iter() {
        if readout.retractions.contains(fact_id) {
            continue;
        }
        let list = eligible_assertions(assertions, group_rows, eligible, citation_keys);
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
    // Slot membership keys on the structured column tuple — never the
    // claim_slot string, whose historical pipe-joined encoding collapsed
    // '|'-bearing predicates/scopes into false singleton collisions.
    let mut slot_set: std::collections::HashSet<super::ClaimSlotKey> = std::collections::HashSet::new();
    for fact in facts.iter() {
        if fact.slot_cardinality == "single" && assertions_map.contains_key(&fact.fact_id) {
            slot_set.insert(super::ClaimSlotKey::from_fact(fact));
        }
    }
    let mut singleton_slots: HashMap<super::ClaimSlotKey, Vec<usize>> = HashMap::new();
    for (idx, fact) in facts.iter().enumerate() {
        if fact.slot_cardinality == "single" && slot_set.contains(&super::ClaimSlotKey::from_fact(fact)) {
            singleton_slots.entry(super::ClaimSlotKey::from_fact(fact)).or_default().push(idx);
        }
    }
    let mut slot_order: Vec<super::ClaimSlotKey> = singleton_slots.keys().cloned().collect();
    slot_order.sort_unstable();
    // T2 singleton pre-heal: a legacy merged singleton row whose surviving
    // assertions (at <= as_of) unambiguously project a different object
    // text must enter the slot timeline under its SURVIVING measurement
    // identity. Without this the stale write-time text keys the row — a
    // revoked-"1 mW" legacy row surviving as "1 MW" would falsely agree
    // with a live same-date "1 mW" row instead of conflicting with it.
    // (The full projection loop below re-applies the same healing with
    // interval refinement; both writes are deterministic and agree.)
    for slot in &slot_order {
        for &member in &singleton_slots[slot] {
            let Some(list) = eligible_map.get(&facts[member].fact_id) else { continue };
            let mut surviving: Vec<&str> = Vec::new();
            for (assertion, _) in list {
                if assertion.valid_from_epoch <= as_of_epoch {
                    surviving.push(assertion.object_text.as_str());
                }
            }
            let Some(first) = surviving.first() else { continue };
            let ambiguous = surviving[1..]
                .iter()
                .any(|other| super::aggregate::measurement_identity_differs(first, other));
            if !ambiguous && facts[member].object_text != *first {
                facts[member].object_text = (*first).to_string();
            }
        }
    }
    // Every fact participating in a recomputed singleton slot is governed
    // by the slot timeline: the recomputation can reopen intervals that
    // write-time supersession closed, so tier reconciliation below must
    // cover them all, not just assertion-carrying rows.
    let mut slot_participants: HashSet<String> = HashSet::new();
    for slot in &slot_order {
        let members = singleton_slots[slot].clone();
        counters.slot_members_processed += members.len();
        for &member in &members {
            slot_participants.insert(facts[member].fact_id.clone());
        }
        let work = recompute_singleton_slot(
            facts,
            &members,
            &eligible_map,
            as_of_epoch,
            incident_edge_facts,
            &mut SingletonRecomputeOut {
                superseded_at: &mut readout.singleton_superseded_at,
                historical_reigns: &mut readout.singleton_historical_reigns,
                active_predecessors: &mut readout.singleton_active_predecessors,
                active_authority_steps: &mut readout.singleton_active_authority_steps,
                coalesced_fact_ids: &mut readout.singleton_coalesced_facts,
            },
        );
        counters.timeline_intervals_built += work.intervals_built;
        counters.timeline_winner_entries += work.winner_entries;
        counters.timeline_participation_lookups += work.participation_lookups;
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
                    if let Some(effective_authority) = list
                        .iter()
                        .filter(|(assertion, _)| assertion.valid_from_epoch <= as_of_epoch)
                        .map(|(assertion, _)| assertion.authority)
                        .max()
                    {
                        fact.authority = effective_authority;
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
    // Facts with no eligible assertions get an empty backing entry,
    // so withdrawn evidence can never resurrect.
    // O(1) row lookups for the readout pass: one index over the fact slice
    // replaces the per-row linear scans.
    let by_fact_id: HashMap<&str, usize> = facts
        .iter()
        .enumerate()
        .map(|(i, f)| (f.fact_id.as_str(), i))
        .collect();
    let coalesced_fact_ids = readout.singleton_coalesced_facts.clone();
    let mut object_text_heals: Vec<(usize, String)> = Vec::new();
    for (fact_id, assertions) in assertions_map.iter() {
        let mut backing: Vec<(String, String)> = Vec::new();
        let mut backing_seen: HashSet<(String, String)> = HashSet::new();
        let mut tag_union: Vec<String> = Vec::new();
        let mut tag_seen: HashSet<String> = HashSet::new();
        let mut surviving_objects: Vec<&str> = Vec::new();
        let family_ids = coalesced_fact_ids
            .get(fact_id)
            .cloned()
            .unwrap_or_else(|| vec![fact_id.clone()]);
        let mut family_assertions = Vec::new();
        for family_id in &family_ids {
            if let Some(list) = eligible_map.get(family_id) {
                family_assertions.extend(list.iter());
            }
        }
        family_assertions.sort_by(|a, b| {
            a.0.valid_from_epoch
                .cmp(&b.0.valid_from_epoch)
                .then_with(|| a.0.assertion_id.cmp(&b.0.assertion_id))
        });
        if !family_assertions.is_empty() {
            let fact_row = by_fact_id.get(fact_id.as_str()).map(|&i| &facts[i]);
            let interval_bound = fact_row.and_then(|f| {
                let currently_valid = f.slot_cardinality == "single"
                    && valid_time_contains(f, as_of_epoch)
                    && f.valid_until_epoch != Some(f.valid_from_epoch);
                currently_valid.then_some((f.valid_from_epoch, f.valid_until_epoch))
            });
            for (assertion, pairs) in family_assertions {
                if assertion.valid_from_epoch > as_of_epoch {
                    continue;
                }
                if let Some((start, end)) = interval_bound {
                    if assertion.valid_from_epoch < start || end.is_some_and(|e| assertion.valid_from_epoch >= e) {
                        continue;
                    }
                }
                surviving_objects.push(assertion.object_text.as_str());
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
        // Surviving-assertion object projection (S1): deterministic order
        // is the time-bounded iteration itself (assertion rows arrive
        // ordered by valid_from_epoch, assertion_id from SQL). Measurement
        // disagreement between two surviving assertions flags the merged
        // row ambiguous; agreement projects the earliest surviving text.
        let mut measurement_ambiguous = false;
        let mut projected_object_text: Option<String> = None;
        if let Some(first) = surviving_objects.first() {
            for other in &surviving_objects[1..] {
                if super::aggregate::measurement_identity_differs(first, other) {
                    measurement_ambiguous = true;
                    break;
                }
            }
            // Non-measurement object texts never "differ" under the
            // measurement rule, so agreement here means exactly what the
            // spec requires: identical measurement identity, or identical
            // text outright. The earliest surviving assertion's text is the
            // evidence-grounded projection.
            if !measurement_ambiguous {
                projected_object_text = Some((*first).to_string());
            }
        }
        let projected_enrichment = by_fact_id
            .get(fact_id.as_str())
            .and_then(|&i| facts[i].object_entity_id.clone());
        let withdrawn = durable_enrichment.get(fact_id).cloned().unwrap_or(None) != projected_enrichment;
        let _ = assertions;
        // T2: an unambiguous surviving projection that disagrees with the
        // durable write-time text heals the in-memory row — a legacy merged
        // row whose revoked assertion left stale text projects exactly the
        // surviving measurement everywhere downstream. Ambiguous rows keep
        // their write-time text untouched (aggregation fails closed on
        // `measurement_ambiguous` either way).
        if !measurement_ambiguous {
            if let Some(projected) = projected_object_text.as_ref() {
                if let Some(&i) = by_fact_id.get(fact_id.as_str()) {
                    if facts[i].object_text != *projected {
                        object_text_heals.push((i, projected.clone()));
                    }
                }
            }
        }
        readout.facts.insert(
            fact_id.clone(),
            FactAssertionProjection {
                backing,
                tags: normalize_tags(&tag_union),
                object_enrichment_withdrawn: withdrawn,
                projected_object_text,
                measurement_ambiguous,
            },
        );
    }
    for (i, healed) in object_text_heals {
        facts[i].object_text = healed;
    }

    // Reconcile staleness tiers with the recomputed interval structure:
    // closed effective intervals are archived history; open effective
    // intervals keep the lifecycle tier of rows that were already open at
    // write time, while rows whose write-time closing alone archived them
    // become hot again when the projection reopens their interval.
    for fact in facts.iter_mut() {
        if !assertions_map.contains_key(&fact.fact_id) && !slot_participants.contains(&fact.fact_id) {
            continue;
        }
        if fact.valid_until_epoch.is_some() {
            fact.staleness_tier = LifecycleState::Archived.as_str().to_string();
        } else if originally_closed.contains(&fact.fact_id) && fact.staleness_tier == "archived" {
            fact.staleness_tier = LifecycleState::Hot.as_str().to_string();
        }
    }
    readout
}

/// Per-fact projection results keyed by fact id. Every fact is
/// unconditionally assertion-backed, so presence in the map is universal
/// for existing rows; a fact with no eligible assertions carries an empty
/// backing and contributes no evidence.
#[derive(Default)]
pub(crate) struct AssertionReadout {
    /// Exact singleton-successor closure provenance: fact_id -> the epoch at
    /// which a later eligible non-retracted same-claim-lane singleton
    /// successor opened and closed this row's clean participation window.
    /// Captured during projection — BEFORE edge correction collapses
    /// `valid_until_epoch` — so a historical read's temporal diagnosis never
    /// depends on what other rows happen to be materialized in the closure.
    pub singleton_superseded_at: HashMap<String, i64>,
    /// All truth-recomputed completed historical reigns of each singleton
    /// row at this as_of: fact_id -> exact `(open display, open epoch,
    /// close display, close epoch, predecessor)` intervals. Each close is a
    /// slot successor's opening in the recomputed timeline — NEVER a
    /// write-time column — so a revoked intermediate successor can never
    /// leak its dates into earlier reigns, and a `corrects`-suppressed row
    /// simply has no entry here.
    pub singleton_historical_reigns: SingletonHistoricalReigns,
    /// Truth-recomputed succession provenance for the active/containing
    /// reign: the winner of the interval immediately before that reign
    /// opened — the fact it truth-natively superseded — or None when the
    /// reign opens the chain or the predecessor interval has no single
    /// winner. NEVER the write-time column: a revoked intermediate successor
    /// leaves no interval in the recomputed chain, so it can never be named
    /// here. Historical reign predecessors live inside `SingletonReign`.
    pub singleton_active_predecessors: HashMap<String, Option<String>>,
    /// Monotonic running-max authority steps for the active/containing
    /// singleton reign of each fact, keyed by fact_id and clipped at as_of.
    pub singleton_active_authority_steps: HashMap<String, Vec<(String, i64, i64)>>,
    /// Canonical singleton winner -> coalesced durable rows whose complete
    /// assertions jointly ground the canonical semantic reign.
    pub singleton_coalesced_facts: HashMap<String, Vec<String>>,
    pub facts: HashMap<String, FactAssertionProjection>,
    /// Owner retracted fact ids, loaded BEFORE projection so withdrawn
    /// beliefs never participate as winners, premises or alert endpoints.
    pub retractions: HashSet<String>,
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
/// Citation tokens of a fact's currently caller-eligible evidence, exactly
/// the resolution rule but available for rows that valid-time containment
/// excluded (superseded premises still need citation-backed alerts).
pub(crate) fn fact_evidence_citations(
    fact: &FactRow,
    readout: &AssertionReadout,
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
    // Every fact is unconditionally assertion-backed: absence from the
    // readout means no assertion rows exist, hence no evidence at all.
    Vec::new()
}

/// Per-fact surviving-evidence oracle for edge evaluation: true iff any
/// caller-eligible, non-revoked citation-backed evidence supports the fact
/// at this as_of. Retracted facts never carry surviving evidence: the
/// owner's withdrawal precedes every downstream truth computation.
fn evidence_ok_map(
    facts: &[FactRow],
    readout: &AssertionReadout,
) -> HashMap<String, bool> {
    let mut out = HashMap::new();
    for fact in facts {
        let ok = !readout.retractions.contains(&fact.fact_id)
            && !fact_evidence_citations(fact, readout).is_empty();
        out.insert(fact.fact_id.clone(), ok);
    }
    out
}


/// Apply deterministic edge effects to the post-projection rows and capture
/// the citation-backed superseded-premise alert pairs. Both consumers of
/// belief resolution (search and profiles) share this step so truth can
/// never disagree between them.
/// The outcome of applying edge effects: the captured alert pairs plus the
/// convergence flag of the underlying bounded fixpoint.
pub(crate) struct EdgeApplication {
    pub pairs: Vec<AlertPairCapture>,
    pub non_convergent: bool,
    /// True when any dependency subgraph exceeded the depth budget during
    /// evaluation — full-table resolutions merge this into completeness.
    pub depth_exceeded: bool,
    /// True when any dependency subgraph exceeded the breadth budget.
    pub breadth_exceeded: bool,
    pub uncertainty_edge_visits: usize,
    /// Measured resolver work forwarded from edge evaluation.
    pub effective_premise_resolutions: usize,
    pub winner_candidates_examined: usize,
    pub correction_rounds: usize,
    pub uncertainty_rounds: usize,
    /// Exact corrected/contradicted endpoint sets from edge evaluation —
    /// the authoritative oracle diagnostics must consult rather than raw
    /// incident edges.
    pub corrected: HashSet<String>,
    pub contradicted: HashSet<String>,
    /// Exact per-fact degradation causes — the authoritative provenance
    /// diagnostics must consult instead of read-wide aggregate completeness.
    pub recheck_causes: HashMap<String, super::edges::RecheckCause>,
}

/// The closure's residual uncertainty surface passed into edge evaluation:
/// which neighbors failed to materialize, and the exact per-neighbor
/// truncation cause. Bundled because the two are always produced together
/// by the closure expansion and consumed together here.
pub(crate) struct ClosureUncertainty<'a> {
    pub unloaded_neighbors: &'a HashSet<String>,
    pub unloaded_causes: &'a HashMap<String, super::edges::RecheckCause>,
}

pub(crate) fn evaluate_and_apply_edges(
    facts: &mut [FactRow],
    as_of_epoch: i64,
    readout: &AssertionReadout,
    scope: &str,
    edges: &[&super::edges::FactEdgeRow],
    uncertainty: &ClosureUncertainty<'_>,
) -> Result<EdgeApplication, StoreError> {
    // Retractions were already applied upstream: `project_assertion_state`
    // excluded retracted facts from eligible assertions and evidence,
    // and `evidence_ok_map` treats them as evidence-free — so edge evaluation
    // here already sees a retracted premise as dead, a retracted correction
    // as inert and a retracted contradiction side as withdrawn.
    let evidence_ok = evidence_ok_map(facts, readout);
    let evaluation = super::edges::evaluate_edges(edges, facts, &evidence_ok, as_of_epoch, scope, uncertainty.unloaded_neighbors, uncertainty.unloaded_causes);
    let retractions = &readout.retractions;

    // Effect application order: owner retraction withdrawal, correction
    // suppression (valid-time), dependency statuses, then explicit
    // contradiction marking.
    for fact in facts.iter_mut() {
        if retractions.contains(&fact.fact_id) {
            fact.valid_until = Some(fact.valid_from.clone());
            fact.valid_until_epoch = Some(fact.valid_from_epoch);
            fact.status = BeliefStatus::Retracted.as_str().to_string();
        }
    }
    for fact in facts.iter_mut() {
        if evaluation.corrected.contains(&fact.fact_id) && valid_time_contains(fact, as_of_epoch) {
            fact.valid_until = Some(fact.valid_from.clone());
            fact.valid_until_epoch = Some(fact.valid_from_epoch);
            fact.status = BeliefStatus::Superseded.as_str().to_string();
        }
        if let Some(status) = evaluation.status_overrides.get(&fact.fact_id) {
            fact.status = status.clone();
        }
        if evaluation.contradicted.contains(&fact.fact_id) && matches!(BeliefStatus::parse(&fact.status), Some(BeliefStatus::Active | BeliefStatus::Conflicted)) {
            fact.status = BeliefStatus::Conflicted.as_str().to_string();
        }
        if evaluation.scoped_conflicted.contains(&fact.fact_id)
            && matches!(BeliefStatus::parse(&fact.status), Some(BeliefStatus::Active | BeliefStatus::Superseded))
        {
            fact.status = BeliefStatus::Conflicted.as_str().to_string();
        }
    }

    let pairs = super::alerts::collect_alert_pairs(facts, &evidence_ok, &evaluation, readout, scope, as_of_epoch);
    let corrected = evaluation.corrected.clone();
    let contradicted = evaluation.contradicted.clone();
    Ok(EdgeApplication {
        pairs,
        non_convergent: evaluation.non_convergent,
        depth_exceeded: evaluation.depth_exceeded,
        breadth_exceeded: evaluation.breadth_exceeded,
        uncertainty_edge_visits: evaluation.uncertainty_edge_visits,
        effective_premise_resolutions: evaluation.effective_premise_resolutions,
        winner_candidates_examined: evaluation.winner_candidates_examined,
        correction_rounds: evaluation.correction_rounds,
        uncertainty_rounds: evaluation.uncertainty_rounds,
        corrected,
        contradicted,
        recheck_causes: evaluation.recheck_causes,
    })
}

pub(crate) fn resolve_visible_beliefs<'a>(
    facts: &'a [FactRow],
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    as_of_epoch: i64,
    scope: &str,
    readout: &AssertionReadout,
) -> Result<Vec<BeliefRow<'a>>, StoreError> {
    let mut valid_rows: Vec<BeliefRow> = Vec::new();
    for (fact_idx, fact) in facts.iter().enumerate() {
        if !scope.is_empty() && !fact.scope.is_empty() && !fact.scope.eq_ignore_ascii_case(scope) {
            continue;
        }
        if !valid_time_contains(fact, as_of_epoch) {
            continue;
        }
        // Assertion-governed rows only: citations, tags and assertion time
        // are computed strictly from the complete groups of currently
        // eligible assertions. An assertion with zero complete groups
        // contributes nothing — joint evidence fails closed as a unit. A
        // fact absent from the readout carries no evidence at all.
        let Some(projection) = readout.facts.get(&fact.fact_id) else { continue; };
        let mut citations = Vec::new();
        let mut assertion_rows = Vec::new();
        for (passage, revision) in &projection.backing {
            assertion_rows.push((passage.clone(), revision.clone()));
            let token = crate::citation::token_for(passage);
            if !citations.contains(&token) {
                citations.push(token);
            }
        }
        if citations.is_empty() {
            continue;
        }
        valid_rows.push(BeliefRow {
            fact_idx,
            asserted_at: assertion_time_for_supports(&assertion_rows, eligible, &fact.valid_from),
            citations,
            tags: projection.tags.clone(),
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
/// The bounded targeted-load result: the closed fact slice, resolution
/// completeness, and the fail-closed uncertainty surface — every fact
/// reachable through a truth-affecting edge whose slot could NOT be loaded
/// because a resolution budget fired. Evaluation must never treat missing
/// graph information as absence: an unloaded correction or contradiction
/// neighbor makes its loaded peers unverifiable rather than happily active.
/// Measured closure work, threaded into `ResolutionCounters` for the
/// deterministic scale and observability regression tests — measurement
/// only, never an input to resolution.
#[derive(Default)]
pub(crate) struct ClosureMeasurements {
    /// Real SQL executions measured inside the closure itself: per-fact
    /// slot lookups, per-slot member-id queries and slot-metadata index
    /// builds, captured as store-counter deltas across the closure body.
    /// Exact `FactRow`s materialized from the initial target slots — 1 for
    /// a single-row isolated explain.
    pub initial_rows_materialized: usize,
    pub slot_lookup_queries: usize,
    pub slot_member_queries: usize,
    pub slot_metadata_scans: usize,
    /// Nodes and slots the reachable-component discovery touched.
    pub component_nodes_discovered: usize,
    pub component_slots_discovered: usize,
}

pub(crate) struct ClosureResult {
    pub facts: Vec<FactRow>,
    pub completeness: ResolutionCompleteness,
    pub unloaded_neighbors: HashSet<String>,
    /// Exact truncation cause per unloaded neighbor, recorded at the moment
    /// of rejection — depth-driven and breadth-driven unloadings degrade
    /// their dependents for different reasons.
    pub unloaded_causes: HashMap<String, super::edges::RecheckCause>,
    /// Revision-eligible edge indices (into the shared cached graph)
    /// incident to the LOADED rows — including out-of-scope `depends_on`
    /// edges of loaded facts so evaluation still classifies out-of-scope
    /// premises as unavailable. Empty for edge-free isolated targets and
    /// full-table reads never use it.
    pub component_edges: Vec<usize>,
    pub measurements: ClosureMeasurements,
}

pub(crate) fn expand_slots_with_edge_closure(
    store: &Store,
    initial_slots: HashSet<FactSlot>,
    edge_snapshot: &EdgeSnapshot,
    eligible: &HashMap<String, crate::store::RevisionMeta>,
    scope: &str,
) -> Result<ClosureResult, StoreError> {
    let mut completeness = ResolutionCompleteness::Complete;
    let mut unloaded_neighbors: HashSet<String> = HashSet::new();
    let mut unloaded_causes: HashMap<String, super::edges::RecheckCause> = HashMap::new();
    let mut depth_rejected: HashSet<String> = HashSet::new();
    let graph = &edge_snapshot.graph;
    let sql_before = (
        store.slot_lookup_queries.get(),
        store.slot_member_queries.get(),
        store.slot_metadata_scans.get(),
    );
    let revision_eligible = |edge: &super::edges::FactEdgeRow| {
        edge.revision.is_empty() || eligible.contains_key(&edge.revision)
    };

    // Load the initial target slots FIRST and EXACTLY ONCE: the
    // reachable-component discovery seeds from these rows, the edge-free
    // fast path returns them directly, and round 1 of the expansion below
    // reuses the same materialization — never a second scan.
    let slot_sql = format!("SELECT {FACT_COLUMNS} FROM facts
        WHERE project = ?1 AND subject_entity_id = ?2 AND predicate = ?3");
    let mut slot_stmt = store.conn.prepare(&slot_sql)?;
    let mut initial_facts: Vec<FactRow> = Vec::new();
    {
        let mut initial_list: Vec<FactSlot> = initial_slots.iter().cloned().collect();
        initial_list.sort_unstable();
        for slot in &initial_list {
            for row in slot_stmt.query_map(slot.clone(), fact_from_row)? {
                initial_facts.push(row?);
            }
        }
        initial_facts.sort_unstable_by(|a, b| a.fact_id.cmp(&b.fact_id));
        initial_facts.dedup_by(|a, b| a.fact_id == b.fact_id);
    }
    let initial_rows: Vec<String> = initial_facts.iter().map(|fact| fact.fact_id.clone()).collect();
    let initial_rows_materialized = initial_facts.len();
    // Fast path: no initial row is incident to ANY edge — the truth of the
    // target surface cannot depend on the graph at all. Zero edges scanned,
    // zero Tarjan work, zero unrelated-graph overhead: exactly the rows of
    // the initial slots, complete, with an empty component.
    let sql_deltas = |store: &Store, before: (usize, usize, usize)| -> (usize, usize, usize) {
        (
            store.slot_lookup_queries.get().saturating_sub(before.0),
            store.slot_member_queries.get().saturating_sub(before.1),
            store.slot_metadata_scans.get().saturating_sub(before.2),
        )
    };
    if initial_rows.iter().all(|id| !graph.by_endpoint.contains_key(id)) {
        let (sql_lookups, sql_members, sql_metadata) = sql_deltas(store, sql_before);
        return Ok(ClosureResult {
            facts: initial_facts,
            completeness: ResolutionCompleteness::Complete,
            unloaded_neighbors: HashSet::new(),
            unloaded_causes: HashMap::new(),
            component_edges: Vec::new(),
            measurements: ClosureMeasurements {
                initial_rows_materialized,
                slot_lookup_queries: sql_lookups,
                slot_member_queries: sql_members,
                slot_metadata_scans: sql_metadata,
                ..ClosureMeasurements::default()
            },
        });
    }

    // The slot metadata index is demanded ONLY here — past the edge-free
    // fast path, exactly when a connected read genuinely needs slot-mate
    // expansion. Isolated explains and full-table reads never pay the join.
    let slot_index = graph.slot_index(store)?;

    // Discover ONLY the connected truth-affecting component reachable from
    // the initial rows through the prebuilt endpoint index, as a fixpoint
    // over edge reachability AND slot-mate closure: a premise's slot-mates
    // load together with its slot during expansion, so the correction and
    // contradiction edges incident to those mates are exactly as
    // truth-relevant as the edges of edge-reached facts — a corrector of a
    // scoped slot override must reach evaluation or the dominance layering
    // it converges to is invisible. Edge traversal follows depends_on
    // forward (dependent to premise) and corrects/contradicts in both
    // directions over revision-eligible, scope-applicable edges. Unrelated
    // components of the global graph are never scanned, never indexed and
    // never condensed; depth and breadth caps still govern row loading in
    // the expansion below, not this id-only reachability pass.
    let mut component: HashSet<String> = initial_rows.iter().cloned().collect();
    let mut component_slots_discovered = 0usize;
    {
        let mut stack: Vec<String> = initial_rows.clone();
        let mut slots_done: HashSet<FactSlot> = HashSet::new();
        // Slot resolution and member expansion run entirely against the
        // cached slot metadata — zero per-node SQL no matter how large the
        // connected component grows. Initial rows need no lookup at all
        // (their slots are the fully loaded initial slots), and edge-
        // discovered nodes are edge-incident by construction, so their
        // slots are always in the index.
        while let Some(node) = stack.pop() {
            for &idx in graph.by_endpoint.get(node.as_str()).into_iter().flatten() {
                let edge = &graph.rows[idx];
                if !revision_eligible(edge) || !super::edges::edge_applies_in_scope(scope, edge) {
                    continue;
                }
                let next: Option<&str> = match edge.edge_type.as_str() {
                    "depends_on" if edge.from_fact_id == node => Some(edge.to_fact_id.as_str()),
                    "corrects" | "contradicts" => {
                        if edge.from_fact_id == node {
                            Some(edge.to_fact_id.as_str())
                        } else {
                            Some(edge.from_fact_id.as_str())
                        }
                    }
                    _ => None,
                };
                if let Some(next) = next {
                    if next != node && component.insert(next.to_string()) {
                        stack.push(next.to_string());
                    }
                }
            }
            if let Some(slot) = slot_index.slot_by_fact.get(node.as_str()) {
                if slots_done.insert(slot.clone()) {
                    component_slots_discovered += 1;
                    if let Some(members) = slot_index.members_by_slot.get(slot) {
                        for member in members {
                            if component.insert(member.fact_id.clone()) {
                                stack.push(member.fact_id.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    let component_nodes_discovered = component.len();
    // The component-restricted truth-affecting adjacency, exactly mirroring
    // the shape eval_depends uses — depends_on dependent-to-premise,
    // corrects/contradicts symmetric — but only among reachable nodes.
    // depends_on edges additionally emit directed POTENTIAL-RESTORATION
    // links to same-value single slot-mates of the premise: eval_depends
    // routes restored premises through those carriers, condensing genuine
    // restoration rings into zero-cost SCCs, so a closure that measured
    // depth over stored edges alone would over-reject by one hop and
    // degrade ring members full evaluation proves active. The links are
    // strictly directed dependent-to-carrier, so they never condense
    // acyclic historical chains — an SCC forms only when the carrier truly
    // depends back — and eval_depends still recomputes the exact effective
    // depth over active non-corrected rows, so an over-condensed closure
    // can never activate what full evaluation degrades.
    let mut adjacency: HashMap<&str, Vec<&str>> = HashMap::new();
    for node in &component {
        for &idx in graph.by_endpoint.get(node.as_str()).into_iter().flatten() {
            let edge = &graph.rows[idx];
            if !revision_eligible(edge) || !super::edges::edge_applies_in_scope(scope, edge) {
                continue;
            }
            match edge.edge_type.as_str() {
                "depends_on" if edge.from_fact_id == *node => {
                    if component.contains(edge.to_fact_id.as_str()) {
                        adjacency
                            .entry(edge.from_fact_id.as_str())
                            .or_default()
                            .push(edge.to_fact_id.as_str());
                        // Potential-restoration links: same-value single
                        // mates of the premise, scope-compatible with this
                        // read — unscoped reads never cross claim lanes,
                        // scoped reads reach global and exactly-matching
                        // scoped mates.
                        // Potential-restoration candidate lookup in O(1)
                        // per depends_on edge: the premise's member record
                        // by direct index, and the same-value singleton
                        // candidate set by (slot, object key) — never a
                        // linear scan of the slot's member list, no matter
                        // how long the slot's history grows.
                        if let Some((slot, to_position)) = slot_index.member_by_fact.get(edge.to_fact_id.as_str()) {
                            if let Some(members) = slot_index.members_by_slot.get(slot) {
                                let to_meta = &members[*to_position];
                                if to_meta.is_single {
                                    let empty: Vec<usize> = Vec::new();
                                    let candidates = slot_index
                                        .single_by_slot_value
                                        .get(&(slot.clone(), to_meta.object_key.clone()))
                                        .unwrap_or(&empty);
                                    for &mate_position in candidates {
                                        let mate = &members[mate_position];
                                        if mate.fact_id == edge.to_fact_id {
                                            continue;
                                        }
                                        let scope_compatible = if scope.is_empty() {
                                            mate.scope.eq_ignore_ascii_case(&to_meta.scope)
                                        } else {
                                            mate.scope.is_empty() || mate.scope.eq_ignore_ascii_case(scope)
                                        };
                                        if scope_compatible && component.contains(mate.fact_id.as_str()) {
                                            adjacency
                                                .entry(edge.from_fact_id.as_str())
                                                .or_default()
                                                .push(mate.fact_id.as_str());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                "corrects" | "contradicts" => {
                    let other = if edge.from_fact_id == *node {
                        edge.to_fact_id.as_str()
                    } else {
                        edge.from_fact_id.as_str()
                    };
                    if other != node.as_str() && component.contains(other) {
                        adjacency.entry(node.as_str()).or_default().push(other);
                    }
                }
                _ => {}
            }
        }
    }
    for targets in adjacency.values_mut() {
        targets.sort_unstable();
        targets.dedup();
    }

    // SCC condensation over the REACHABLE COMPONENT ONLY, exactly mirroring
    // eval_depends: closure depth is measured in CONDENSED hops, so members
    // of one dependency ring (any size) sit at condensed depth 0 relative to
    // each other and materialize completely, while acyclic chains — whose
    // SCCs are all singletons — still stop strictly at MAX_EDGE_DEPTH.
    // Unrelated components never enter the condensation.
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
    let mut depth_of: HashMap<String, usize> = HashMap::new();
    // Depth is a property of the SLOT, not of the individual row that
    // discovered it: every row loaded from an expanded slot inherits that
    // slot's depth, so a sibling fact sharing the slot can never reset its
    // own depth to 0 and bypass MAX_EDGE_DEPTH through slot-mate expansion.
    let mut slot_depth: HashMap<FactSlot, usize> = initial_slots.iter().map(|slot| (slot.clone(), 0usize)).collect();
    let mut slot_facts: HashMap<FactSlot, Vec<String>> = HashMap::new();
    // Which neighbor fact ids caused a slot to be queued: when a frontier is
    // rejected wholesale by the breadth cap, these are exactly the unloaded
    // neighbors the fail-closed uncertainty surface must carry.
    let mut slot_sources: HashMap<FactSlot, Vec<String>> = HashMap::new();
    let mut expansion_loaded = 0usize;
    let mut initial_loaded = 0usize;
    let mut frontier: HashSet<FactSlot> = initial_slots;
    // Persistent expansion worklist: a fact re-enters it whenever relaxation
    // discovers a strictly smaller condensed depth for it, so a longer path
    // discovered first can never block a shorter valid path.
    let mut pending_expand: Vec<String> = Vec::new();
    let mut first_round = true;
    while !frontier.is_empty() || !pending_expand.is_empty() {
        let mut batch: Vec<FactSlot> = frontier.drain().filter(|slot| !loaded_slots.contains(slot)).collect();
        let initial_round = first_round;
        // Pre-materialization breadth guard: the initial target surface is
        // always loaded in full, but an expansion frontier that would push
        // discovery past the breadth cap is never scanned — one frontier
        // decision, zero excess SQL on wide single-frontier hubs.
        let breadth_cap = initial_loaded
            .saturating_mul(super::edges::MAX_EDGE_VISITED)
            .clamp(super::edges::MAX_EDGE_VISITED, 4096);
        if !initial_round && expansion_loaded + batch.len() > breadth_cap {
            completeness = ResolutionCompleteness::BreadthExceeded;
            for slot in batch.drain(..) {
                for neighbor in slot_sources.remove(&slot).into_iter().flatten() {
                    unloaded_causes.entry(neighbor.clone())
                        .and_modify(|cause| *cause = cause.merge(super::edges::RecheckCause::BreadthExceeded))
                        .or_insert(super::edges::RecheckCause::BreadthExceeded);
                    unloaded_neighbors.insert(neighbor);
                }
            }
        } else {
            batch.sort_unstable();
        }
        let mut round_new: Vec<String> = Vec::new();
        for slot in batch {
            if !initial_round {
                // The frontier lower bound counts one row per slot. Check
                // the exact count using the logical-slot index before reading
                // any fact payload so large slots are admitted all or none.
                let count: usize = store.conn.prepare_cached(
                    "SELECT COUNT(*) FROM facts WHERE project = ?1 AND subject_entity_id = ?2 AND predicate = ?3"
                )?.query_row(rusqlite::params![slot.0, slot.1, slot.2], |row| row.get(0))?;
                if expansion_loaded + count > breadth_cap {
                    completeness = ResolutionCompleteness::BreadthExceeded;
                    for neighbor in slot_sources.remove(&slot).into_iter().flatten() {
                        unloaded_causes.entry(neighbor.clone())
                            .and_modify(|cause| *cause = cause.merge(super::edges::RecheckCause::BreadthExceeded))
                            .or_insert(super::edges::RecheckCause::BreadthExceeded);
                        unloaded_neighbors.insert(neighbor);
                    }
                    continue;
                }
            }
            loaded_slots.insert(slot.clone());
            let depth = slot_depth.get(&slot).copied().unwrap_or(0);
            // Round 1 reuses the initial materialization exactly — the
            // target slots are never scanned twice in one closure.
            if initial_round {
                for row in initial_facts.iter().filter(|fact| {
                    (fact.project.as_str(), fact.subject_entity_id.as_str(), fact.predicate.as_str())
                        == (slot.0.as_str(), slot.1.as_str(), slot.2.as_str())
                }) {
                    slot_facts.entry(slot.clone()).or_default().push(row.fact_id.clone());
                    if loaded.insert(row.fact_id.clone()) {
                        depth_of
                            .entry(row.fact_id.clone())
                            .and_modify(|d| *d = (*d).min(depth))
                            .or_insert(depth);
                        round_new.push(row.fact_id.clone());
                        facts.push(row.clone());
                    }
                }
            } else {
                for row in slot_stmt.query_map(slot.clone(), fact_from_row)? {
                    let row = row?;
                    slot_facts.entry(slot.clone()).or_default().push(row.fact_id.clone());
                    if loaded.insert(row.fact_id.clone()) {
                        depth_of
                            .entry(row.fact_id.clone())
                            .and_modify(|d| *d = (*d).min(depth))
                            .or_insert(depth);
                        round_new.push(row.fact_id.clone());
                        expansion_loaded += 1;
                        facts.push(row);
                    }
                }
            }
        }
        if initial_round {
            initial_loaded = round_new.len();
        }
        first_round = false;
        pending_expand.extend(round_new);
        if pending_expand.is_empty() {
            continue;
        }
        // Depth is measured in CONDENSED SCC hops and evaluated PER EDGE:
        // an intra-ring edge costs 0, so a node already at MAX_EDGE_DEPTH
        // still expands its zero-cost ring mates completely (8 + 0 = 8 is
        // never rejected), while any edge that would push past the cap is
        // rejected individually — and its target joins the fail-closed
        // unloaded surface rather than silently vanishing.
        let mut neighbor_depth: HashMap<String, usize> = HashMap::new();
        let expanding: Vec<String> = std::mem::take(&mut pending_expand);
        for fact_id in &expanding {
            let depth = depth_of.get(fact_id).copied().unwrap_or(0);
            for neighbor in adjacency.get(fact_id.as_str()).into_iter().flatten() {
                let next_depth = depth + condensed_step(fact_id, neighbor);
                if next_depth > super::edges::MAX_EDGE_DEPTH {
                    // Deferred depth rejection: a neighbor rejected at this
                    // hop may still load through another path — slot-mate
                    // expansion of a zero-cost ring mate is the load-bearing
                    // case — so completeness is only downgraded at the very
                    // end, and only when the rejected neighbor genuinely
                    // never materialized.
                    depth_rejected.insert((*neighbor).to_string());
                    unloaded_causes.entry((*neighbor).to_string())
                        .and_modify(|cause| *cause = cause.merge(super::edges::RecheckCause::DepthExceeded))
                        .or_insert(super::edges::RecheckCause::DepthExceeded);
                    unloaded_neighbors.insert((*neighbor).to_string());
                    continue;
                }
                let existing = depth_of.get(*neighbor).copied();
                match existing {
                    None => {
                        let entry = neighbor_depth.entry((*neighbor).to_string()).or_insert(next_depth);
                        *entry = (*entry).min(next_depth);
                    }
                    Some(current) if next_depth < current => {
                        // Relaxation: a strictly shorter condensed path
                        // reached later re-expands the fact at its improved
                        // depth, so discovery order can never freeze a
                        // longer path into the closure.
                        depth_of.insert((*neighbor).to_string(), next_depth);
                        pending_expand.push((*neighbor).to_string());
                        let entry = neighbor_depth.entry((*neighbor).to_string()).or_insert(next_depth);
                        *entry = (*entry).min(next_depth);
                    }
                    _ => {}
                }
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
                // Relaxation is slot-wide: every already-loaded mate of a
                // re-deepened slot re-expands at the improved depth too.
                if let Some(current) = slot_depth.get(&slot).copied() {
                    if depth < current {
                        slot_depth.insert(slot.clone(), depth);
                        if let Some(mates) = slot_facts.get(&slot) {
                            for mate in mates {
                                if depth_of.get(mate).is_some_and(|d| depth < *d) {
                                    depth_of.insert(mate.clone(), depth);
                                }
                                pending_expand.push(mate.clone());
                            }
                        }
                    }
                } else {
                    slot_depth.insert(slot.clone(), depth);
                }
                slot_sources.entry(slot.clone()).or_default().push(fact_id.clone());
                frontier.insert(slot);
            }
        }
    }
    // A neighbor that was ultimately loaded through another path carries no
    // uncertainty: only facts whose truth contribution is genuinely absent
    // seed the fail-closed surface.
    for fact_id in loaded.iter() {
        unloaded_neighbors.remove(fact_id);
        unloaded_causes.remove(fact_id);
    }
    // Deferred depth accounting: completeness degrades only when some
    // depth-rejected neighbor never materialized through any other path.
    if completeness == ResolutionCompleteness::Complete
        && depth_rejected.iter().any(|id| !loaded.contains(id))
    {
        completeness = ResolutionCompleteness::DepthExceeded;
    }
    facts.sort_unstable_by(|a, b| a.fact_id.cmp(&b.fact_id));
    facts.dedup_by(|a, b| a.fact_id == b.fact_id);
    // Every revision-eligible edge incident to the LOADED rows — unfiltered
    // by scope applicability: out-of-scope `depends_on` edges of loaded
    // facts must reach evaluation so their premises classify as unavailable
    // rather than absent. Edges between two unloaded component nodes are
    // strictly inert to evaluation, so they never enter the slice — the
    // edge count a targeted read pays for is bounded by what it actually
    // materialized, not by the size of the reachable component.
    let mut component_edges: Vec<usize> = Vec::new();
    {
        let mut seen = HashSet::new();
        for node in &loaded {
            for &idx in graph.by_endpoint.get(node.as_str()).into_iter().flatten() {
                if revision_eligible(&graph.rows[idx]) && seen.insert(idx) {
                    component_edges.push(idx);
                }
            }
        }
        component_edges.sort_unstable();
    }
    let (sql_lookups, sql_members, sql_metadata) = sql_deltas(store, sql_before);
    Ok(ClosureResult {
        facts,
        completeness,
        unloaded_neighbors,
        unloaded_causes,
        component_edges,
        measurements: ClosureMeasurements {
            initial_rows_materialized,
            component_nodes_discovered,
            component_slots_discovered,
            slot_lookup_queries: sql_lookups,
            slot_member_queries: sql_members,
            slot_metadata_scans: sql_metadata,
        },
    })
}

pub(crate) fn logical_slot(fact: &FactRow) -> (String, String, String) {
    // Scope is intentionally excluded: scoped beliefs are overlays of the same
    // logical claim, not independent truths. The stored claim_slot retains its
    // durable scope suffix for write-time exact-slot lineage and auditing.
    (fact.project.clone(), fact.subject_entity_id.clone(), fact.predicate.clone())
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
    let tier = LifecycleState::parse(&fact.staleness_tier);
    let historical_valid_archived = tier == Some(LifecycleState::Archived)
        && fact.valid_until_epoch.is_some_and(|until| as_of_epoch < until);
    include_archived || tier == Some(LifecycleState::Hot) || historical_valid_archived
}
