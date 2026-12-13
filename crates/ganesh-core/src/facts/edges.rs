//! Bounded, deterministic fact-dependency edges (`depends_on`, `corrects`,
//! `contradicts`, `related_to`) and their zero-LLM read-time evaluation.
//!
//! Edges are durable project-scoped records; their EFFECT on beliefs is
//! derived at read time from the same assertion-projection inputs as truth
//! maintenance, never stored as mutable fact state. An edge carrying a
//! `revision` is valid only while that revision is caller-eligible and
//! non-revoked, so revoking the establishing evidence withdraws the edge
//! exactly like withdrawing support withdraws an assertion.

use rusqlite::params;
use std::collections::{HashMap, HashSet};

use crate::store::{Store, StoreError};
use crate::types::now_rfc3339;

use super::{invalid_fact, FactRow};

pub const EDGE_TYPES: [&str; 4] = ["depends_on", "corrects", "contradicts", "related_to"];

/// Maximum dependency-chain depth evaluated transitively. Beyond this depth a
/// premise is treated as unverifiable (fail-closed), so cyclic or runaway
/// graphs always terminate deterministically.
pub(crate) const MAX_EDGE_DEPTH: usize = 8;
/// Maximum number of distinct nodes one evaluation may visit.
pub(crate) const MAX_EDGE_VISITED: usize = 256;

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
    #[allow(dead_code)]
    pub edge_id: String,
    #[allow(dead_code)]
    pub project: String,
    pub from_fact_id: String,
    pub to_fact_id: String,
    pub edge_type: String,
    pub revision: String,
}

pub(crate) fn edge_id_for(project: &str, from: &str, to: &str, edge_type: &str) -> String {
    let input = format!("ganesh-fact-edge-v1|{project}|{from}|{to}|{edge_type}");
    format!("edge-{}", &crate::citation::sha256_hex(input.as_bytes())[..24])
}

fn fact_project(store: &Store, fact_id: &str) -> Result<Option<String>, StoreError> {
    match store.conn.query_row("SELECT project FROM facts WHERE fact_id = ?1", params![fact_id], |r| r.get(0)) {
        Ok(project) => Ok(Some(project)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Owner-only write boundary for one durable edge. Both endpoints must exist
/// inside the edge's project: cross-project edges are rejected because they
/// would leak existence or state across the credential boundary, and memory
/// truth is project-local. Self-loops and unknown edge types are malformed.
/// The optional establishing revision must exist when provided.
pub fn upsert_fact_edge(store: &mut Store, spec: &FactEdgeSpec) -> Result<FactEdgeReceipt, StoreError> {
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
        match fact_project(store, endpoint)? {
            None => return Err(invalid_fact(format!("fact {endpoint} does not exist in project {:?}", spec.project))),
            Some(project) if project != spec.project => {
                return Err(invalid_fact(format!("fact {endpoint} does not exist in project {:?}", spec.project)));
            }
            Some(_) => {}
        }
    }
    if !spec.revision.is_empty() && !crate::store::revision_exists(store, &spec.revision) {
        return Err(invalid_fact(format!("edge revision {} does not exist", spec.revision)));
    }
    let edge_id = edge_id_for(&spec.project, &spec.from_fact_id, &spec.to_fact_id, &spec.edge_type);
    let tx = store.conn.transaction()?;
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO fact_edges (edge_id, project, from_fact_id, to_fact_id, edge_type, revision, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![edge_id, spec.project, spec.from_fact_id, spec.to_fact_id, spec.edge_type, spec.revision, now_rfc3339()],
    )?;
    tx.commit()?;
    store.note_content_mutation();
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
    let mut stmt = store.conn.prepare(
        "SELECT edge_id, project, from_fact_id, to_fact_id, edge_type, revision FROM fact_edges ORDER BY edge_id"
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(FactEdgeRow {
            edge_id: row.get(0)?,
            project: row.get(1)?,
            from_fact_id: row.get(2)?,
            to_fact_id: row.get(3)?,
            edge_type: row.get(4)?,
            revision: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Dependency-adjusted evaluation of the whole edge graph at one as_of.
pub(crate) struct EdgeEvaluation {
    /// fact_id -> "needs_recheck" | "stale_dependency" for depends_on chains.
    pub status_overrides: HashMap<String, String>,
    /// Endpoints of contradicts edges whose sides are both currently active.
    pub contradicted: HashSet<String>,
    /// Facts suppressed because an active correcting fact references them.
    pub corrected: HashSet<String>,
    /// Superseded facts that are premises of currently active dependents —
    /// the stale-dependency alert surface.
    pub stale_premises: HashSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NodeStatus {
    Active,
    StaleDependency,
    NeedsRecheck,
    /// Not currently active for ordinary (non-edge) reasons: no surviving
    /// eligible evidence, outside its effective interval, or superseded.
    Inactive,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum PremiseQuality {
    Active,
    Stale,
    Dead,
}

struct Evaluator<'a> {
    /// Pre-indexed depends_on adjacency keyed by dependent fact id: chain
    /// traversal is O(1) per lookup instead of a linear scan over all edges
    /// for every node — large stores with many edges stay sub-quadratic.
    depends_on_by_from: HashMap<&'a str, Vec<&'a FactEdgeRow>>,
    facts: HashMap<String, &'a FactRow>,
    evidence_ok: &'a HashMap<String, bool>,
    as_of_epoch: i64,
    active_slots: HashMap<(String, String, String), Vec<String>>,
    memo: HashMap<String, NodeStatus>,
    in_progress: HashSet<String>,
    visited: usize,
}

impl<'a> Evaluator<'a> {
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
        self.evidence_ok.get(fact_id).copied().unwrap_or(false)
            && super::query::valid_time_contains(fact, self.as_of_epoch)
            && (matches!(fact.status.as_str(), "active" | "conflicted")
                || (fact.status == "superseded" && fact.valid_until_epoch.is_some_and(|u| self.as_of_epoch < u)))
    }

    /// The premise is superseded when a DIFFERENT fact is the current active
    /// winner of its logical slot. Only singleton slots supersede.
    fn slot_superseded(&self, fact_id: &str) -> bool {
        let Some(fact) = self.facts.get(fact_id) else { return false };
        if fact.slot_cardinality != "single" {
            return false;
        }
        self.active_slots
            .get(&super::query::logical_slot(fact))
            .is_some_and(|winners| winners.iter().any(|id| id != fact_id))
    }

    fn node_status(&mut self, fact_id: &str, depth: usize) -> NodeStatus {
        if let Some(status) = self.memo.get(fact_id) {
            return *status;
        }
        if self.in_progress.contains(fact_id) {
            // Cycle back-edge: circular premises cannot independently falsify
            // each other; each node's own evidence state still applies. This
            // keeps cycles deterministic without hiding genuine evidence loss.
            return NodeStatus::Active;
        }
        if depth >= MAX_EDGE_DEPTH {
            // Depth bound reached: the premise chain is unverifiable.
            return NodeStatus::NeedsRecheck;
        }
        self.in_progress.insert(fact_id.to_string());
        let status = self.node_status_inner(fact_id, depth);
        self.in_progress.remove(fact_id);
        self.memo.insert(fact_id.to_string(), status);
        status
    }

    fn node_status_inner(&mut self, fact_id: &str, depth: usize) -> NodeStatus {
        if !self.active_at(fact_id) {
            return NodeStatus::Inactive;
        }
        // The traversal budget is chain-scoped: it exists so cyclic or
        // adversarial depends_on graphs always terminate, never to cap the
        // number of edge-free facts in the store. Facts without outgoing
        // dependency edges have no premise chain to verify at all, so they
        // neither consume budget nor can be marked unverifiable — otherwise
        // every fact past the 256th in a large edge-free store would be
        // spuriously withheld as needs_recheck.
        // Copy the premise ids up front: the recursive evaluation below
        // borrows the evaluator mutably, so the adjacency lookup cannot stay
        // borrowed across the loop.
        let premise_ids: Vec<String> = match self.depends_on_by_from.get(fact_id) {
            Some(edges) => edges.iter().map(|e| e.to_fact_id.clone()).collect(),
            None => return NodeStatus::Active,
        };
        if self.visited >= MAX_EDGE_VISITED {
            return NodeStatus::NeedsRecheck;
        }
        self.visited += 1;
        let mut worst = PremiseQuality::Active;
        for premise_id in premise_ids {
            let quality = self.premise_quality(&premise_id, depth + 1);
            if quality > worst {
                worst = quality;
            }
        }
        match worst {
            PremiseQuality::Dead => NodeStatus::NeedsRecheck,
            PremiseQuality::Stale => NodeStatus::StaleDependency,
            PremiseQuality::Active => NodeStatus::Active,
        }
    }

    fn premise_quality(&mut self, premise_id: &str, depth: usize) -> PremiseQuality {
        if self.in_progress.contains(premise_id) {
            return PremiseQuality::Active;
        }
        let status = self.node_status(premise_id, depth);
        match status {
            NodeStatus::Active => PremiseQuality::Active,
            NodeStatus::StaleDependency => PremiseQuality::Stale,
            NodeStatus::NeedsRecheck => PremiseQuality::Dead,
            NodeStatus::Inactive => {
                if self.slot_superseded(premise_id) {
                    // Value-level restoration: when the slot's current active
                    // winner carries the SAME object identity as the inactive
                    // premise, the belief the dependent relied on is current
                    // truth again — the premise is restored regardless of
                    // which durable row now carries it.
                    if self.slot_winner_same_value(premise_id) {
                        PremiseQuality::Active
                    } else {
                        PremiseQuality::Stale
                    }
                } else {
                    PremiseQuality::Dead
                }
            }
        }
    }

    /// The slot's current active winner object-matches the given premise.
    fn slot_winner_same_value(&self, premise_id: &str) -> bool {
        let Some(premise) = self.facts.get(premise_id) else { return false };
        if premise.slot_cardinality != "single" {
            return false;
        }
        let premise_key = super::object_identity_key(premise.object_entity_id.as_deref(), &premise.object_text);
        self.active_slots
            .get(&super::query::logical_slot(premise))
            .is_some_and(|winners| {
                winners.iter().filter(|id| *id != premise_id).any(|id| {
                    self.facts.get(id).is_some_and(|winner| {
                        super::object_identity_key(winner.object_entity_id.as_deref(), &winner.object_text) == premise_key
                    })
                })
            })
    }
}

/// Evaluate every edge over the post-projection fact rows. `evidence_ok`
/// carries, per fact, whether any caller-eligible non-revoked evidence backs
/// it at this as_of (assertion backing or legacy visible citations); it is
/// computed by the caller because it needs citation-ledger access.
pub(crate) fn evaluate_edges(
    edges: &[FactEdgeRow],
    facts: &[FactRow],
    evidence_ok: &HashMap<String, bool>,
    as_of_epoch: i64,
) -> EdgeEvaluation {
    // Valid edges only: an edge whose establishing revision is set but no
    // longer caller-eligible (revoked or hidden) is inert. Callers prefilter
    // eligibility into the evidence map keys, so revision validity is checked
    // there — edges with a revision absent from the eligible set are dropped
    // by the loader-side filter in `valid_edges`.
    let fact_index: HashMap<String, &FactRow> = facts.iter().map(|f| (f.fact_id.clone(), f)).collect();
    let mut depends_on_by_from: HashMap<&str, Vec<&FactEdgeRow>> = HashMap::new();
    for edge in edges.iter().filter(|e| e.edge_type == "depends_on") {
        depends_on_by_from.entry(edge.from_fact_id.as_str()).or_default().push(edge);
    }
    let mut active_slots: HashMap<(String, String, String), Vec<String>> = HashMap::new();
    {
        let probe = Evaluator {
            depends_on_by_from: depends_on_by_from.clone(),
            facts: fact_index.clone(),
            evidence_ok,
            as_of_epoch,
            active_slots: HashMap::new(),
            memo: HashMap::new(),
            in_progress: HashSet::new(),
            visited: 0,
        };
        for fact in facts {
            if fact.slot_cardinality == "single" && probe.active_at(&fact.fact_id) {
                active_slots
                    .entry(super::query::logical_slot(fact))
                    .or_default()
                    .push(fact.fact_id.clone());
            }
        }
    }
    let mut evaluator = Evaluator {
        depends_on_by_from,
        facts: fact_index,
        evidence_ok,
        as_of_epoch,
        active_slots,
        memo: HashMap::new(),
        in_progress: HashSet::new(),
        visited: 0,
    };

    let mut status_overrides = HashMap::new();
    let mut stale_premises = HashSet::new();
    for fact in facts {
        match evaluator.node_status(&fact.fact_id, 0) {
            NodeStatus::NeedsRecheck => {
                status_overrides.insert(fact.fact_id.clone(), "needs_recheck".to_string());
            }
            NodeStatus::StaleDependency => {
                status_overrides.insert(fact.fact_id.clone(), "stale_dependency".to_string());
                for edge in evaluator.depends_on_by_from.get(fact.fact_id.as_str()).into_iter().flatten() {
                    if evaluator.slot_superseded(&edge.to_fact_id) {
                        stale_premises.insert(edge.to_fact_id.clone());
                    }
                }
            }
            _ => {}
        }
    }

    let mut contradicted = HashSet::new();
    let mut corrected = HashSet::new();
    for edge in edges {
        match edge.edge_type.as_str() {
            "contradicts" => {
                if evaluator.active_at(&edge.from_fact_id) && evaluator.active_at(&edge.to_fact_id) {
                    contradicted.insert(edge.from_fact_id.clone());
                    contradicted.insert(edge.to_fact_id.clone());
                }
            }
            "corrects" => {
                // from corrects to: while the correcting fact is currently
                // active, the corrected fact is suppressed as current truth.
                if evaluator.active_at(&edge.from_fact_id) {
                    corrected.insert(edge.to_fact_id.clone());
                }
            }
            _ => {}
        }
    }

    EdgeEvaluation { status_overrides, contradicted, corrected, stale_premises }
}

/// Drop edges whose establishing revision is set but no longer eligible.
pub(crate) fn valid_edges(
    edges: Vec<FactEdgeRow>,
    eligible: &HashMap<String, crate::store::RevisionMeta>,
) -> Vec<FactEdgeRow> {
    edges
        .into_iter()
        .filter(|edge| edge.revision.is_empty() || eligible.contains_key(&edge.revision))
        .collect()
}
