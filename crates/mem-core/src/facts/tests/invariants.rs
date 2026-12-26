//! F8 — Seeded cross-operation invariant & reference-evaluator suite for the
//! M4-D memory-native verbs (`timeline`, `diff`). Zero external crates, zero
//! schema changes: exercises randomized revision lifecycles, conjunctive
//! support groups, scoped case variants, retroactive insertions, authority
//! ties, retractions, and truth-affecting edges against universal invariants
//! and an independent brute-force reference model.

use super::*;
use crate::facts::verbs::{
    memory_diff_snapshot, memory_timeline_snapshot, DiffFact, MemoryDiffRequest,
    MemoryDiffResponse, MemoryTimelineRequest, MemoryTimelineResponse, TimelineEntry,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const DATES: [&str; 8] = [
    "2026-01-01",
    "2026-02-01",
    "2026-03-01",
    "2026-04-01",
    "2026-05-01",
    "2026-06-01",
    "2026-07-01",
    "2026-08-01",
];
const CITIES: [&str; 4] = ["Paris", "Rome", "Berlin", "Lisbon"];
const CORE_SCOPES: [&str; 3] = ["", "prod", "PROD"];
const CHAOS_SCOPES: [&str; 4] = ["", "prod", "PROD", "staging"];
const EDGE_TYPES: [&str; 3] = ["depends_on", "corrects", "contradicts"];
const CHECK_SCOPES: [&str; 2] = ["", "prod"];
const CHECK_DATES: [&str; 3] = ["2026-02-01", "2026-04-01", "2026-07-01"];

/// Deterministic xorshift64 PRNG so every failing scenario reproduces from its
/// single printed seed with zero external dependencies.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // Avoid the zero fixed point of xorshift64.
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15).max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn chance(&mut self, num: usize, den: usize) -> bool {
        self.usize(den) < num
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.usize(i + 1);
            items.swap(i, j);
        }
    }
}

#[derive(Clone, Debug)]
struct SimRev {
    id: String,
    article: String,
    effective_from: Option<&'static str>,
    effective_until: Option<&'static str>,
    supersedes: Option<String>,
    supersede_scope: &'static str,
    supersede_mode: &'static str,
    supports: Vec<String>,
    revoked: bool,
    /// Imported after fact writes so write-time eligibility permits facts
    /// grounded in base revisions that later get superseded or lose support.
    is_later_lifecycle: bool,
    text: String,
}

#[derive(Clone, Debug)]
struct SimWrite {
    key: String,
    predicate: &'static str,
    object: &'static str,
    cardinality: &'static str,
    scope: &'static str,
    valid_from: &'static str,
    authority: i64,
    groups: Vec<Vec<usize>>, // indices into Scenario::revs
}

#[derive(Clone, Debug)]
struct SimEdge {
    from_write: usize,
    to_write: usize,
    edge_type: &'static str,
}

#[derive(Clone, Debug)]
struct Scenario {
    is_core: bool,
    revs: Vec<SimRev>,
    writes: Vec<SimWrite>,
    retractions: Vec<usize>, // indices into writes
    edges: Vec<SimEdge>,
    reconfirmation_pair: Option<(usize, usize)>, // (first_write, reconfirm_write)
}

fn generate_scenario(seed: u64) -> Scenario {
    let mut rng = Rng::new(seed);
    let is_core = seed.is_multiple_of(2);
    let base_count = 3 + rng.usize(2); // 3..=4 base evidence revisions (imported before facts)
    let later_count = 1 + rng.usize(3); // 1..=3 lifecycle revisions (imported after facts)
    let mut revs: Vec<SimRev> = Vec::with_capacity(base_count + later_count);

    // Base revisions: active from 2026-01-01 (or None) so facts can ground on
    // them at write time, with optional scheduled expiry and optional
    // `supports` link to an earlier root base revision.
    for i in 0..base_count {
        let id = format!("s{seed}-r{i}");
        let article = format!("art-{}", i % 3);
        let eff_from = if rng.chance(1, 2) { Some(DATES[0]) } else { None };
        let eff_until = if rng.chance(2, 5) {
            Some(DATES[1 + rng.usize(DATES.len() - 1)]) // 2026-02-01..=2026-08-01
        } else {
            None
        };
        let supports = if i > 0 && rng.chance(1, 3) {
            let candidates: Vec<String> = revs
                .iter()
                .filter(|r| r.supports.is_empty())
                .map(|r| r.id.clone())
                .collect();
            if !candidates.is_empty() {
                vec![candidates[rng.usize(candidates.len())].clone()]
            } else {
                vec![]
            }
        } else {
            vec![]
        };
        let revoked = rng.chance(1, 6);
        let text = format!("Alice lives in a city record {i}.");
        revs.push(SimRev {
            id,
            article,
            effective_from: eff_from,
            effective_until: eff_until,
            supersedes: None,
            supersede_scope: "",
            supersede_mode: "full",
            supports,
            revoked,
            is_later_lifecycle: false,
            text,
        });
    }

    // Later lifecycle revisions: supersede base or earlier later revisions
    // (producing single-hop, transitive, and windowed supersessions) and may
    // themselves be revoked.
    for j in 0..later_count {
        let idx = base_count + j;
        let id = format!("s{seed}-r{idx}");
        let article = format!("art-{}", idx % 3);
        let eff_from_idx = rng.usize(6); // 0..=5
        let eff_until_idx = if rng.chance(2, 5) && eff_from_idx + 1 < DATES.len() {
            Some(eff_from_idx + 1 + rng.usize(DATES.len() - eff_from_idx - 1))
        } else {
            None
        };
        let target = rng.usize(idx);
        let sc = if is_core || rng.chance(1, 2) { "" } else { "prod" };
        let mode = if sc.is_empty() || rng.chance(1, 2) { "full" } else { "partial" };
        let revoked = rng.chance(1, 6);
        let text = format!("Alice lives in a correction record {idx}.");
        revs.push(SimRev {
            id,
            article,
            effective_from: Some(DATES[eff_from_idx]),
            effective_until: eff_until_idx.map(|d| DATES[d]),
            supersedes: Some(revs[target].id.clone()),
            supersede_scope: sc,
            supersede_mode: mode,
            supports: vec![],
            revoked,
            is_later_lifecycle: true,
            text,
        });
    }

    // Helper: choose a base revision index whose effective window (and that of
    // any `supports` revision it depends on) covers `date`.
    let eligible_base_at = |date: &str| -> Vec<usize> {
        revs.iter()
            .enumerate()
            .filter(|(_, r)| {
                !r.is_later_lifecycle
                    && ref_temporal_ok(r, date)
                    && r.supports.iter().all(|sup_id| {
                        revs.iter()
                            .find(|sr| sr.id == *sup_id)
                            .is_some_and(|sr| !sr.is_later_lifecycle && ref_temporal_ok(sr, date))
                    })
            })
            .map(|(i, _)| i)
            .collect()
    };

    let write_count = 3 + rng.usize(4); // 3..=6 writes
    let mut writes: Vec<SimWrite> = Vec::with_capacity(write_count);
    let mut reconfirmation_pair = None;
    for i in 0..write_count {
        let valid_from = DATES[rng.usize(DATES.len() - 1)]; // 0..=6
        let pool = eligible_base_at(valid_from);
        if pool.is_empty() {
            continue;
        }
        let is_multi = !is_core && rng.chance(1, 3);
        let predicate = if is_multi { "member_of" } else { "lives_in" };
        let cardinality = if is_multi { "multi" } else { "single" };
        let scopes: &[&str] = if is_core { &CORE_SCOPES } else { &CHAOS_SCOPES };
        let scope = scopes[rng.usize(scopes.len())];
        let object = CITIES[rng.usize(CITIES.len())];
        let authority = rng.usize(3) as i64; // 0, 1, or 2
        let group_shape = rng.usize(3);
        let pick_pair = |rng: &mut Rng| -> Vec<usize> {
            let a = pool[rng.usize(pool.len())];
            if pool.len() == 1 {
                return vec![a];
            }
            let mut b = pool[rng.usize(pool.len())];
            if b == a {
                b = pool[(rng.usize(pool.len() - 1) + 1) % pool.len()];
            }
            if b == a { vec![a] } else { vec![a, b] }
        };
        let groups = match group_shape {
            0 => vec![vec![pool[rng.usize(pool.len())]]],
            1 => {
                // 2-span conjunctive group.
                vec![pick_pair(&mut rng)]
            }
            _ => {
                // 2 independent single-span groups (disjunctive).
                let pair = pick_pair(&mut rng);
                pair.into_iter().map(|ri| vec![ri]).collect()
            }
        };
        writes.push(SimWrite {
            key: format!("s{seed}-w{i}"),
            predicate,
            object,
            cardinality,
            scope,
            valid_from,
            authority,
            groups,
        });
    }

    // In a subset of core scenarios, inject an explicit reconfirmation of an
    // earlier write on a later date (same value, scope, authority) so the
    // reconfirmation invariant is always non-vacuously exercised.
    if is_core && rng.chance(1, 2) && !writes.is_empty() {
        let base_idx = rng.usize(writes.len());
        let base = writes[base_idx].clone();
        if let Some(base_d) = DATES.iter().position(|d| *d == base.valid_from) {
            if base_d + 1 < DATES.len() - 1 {
                let later_date = DATES[base_d + 1 + rng.usize(DATES.len() - 2 - base_d)];
                let pool = eligible_base_at(later_date);
                if !pool.is_empty() {
                    let rev_i = pool[rng.usize(pool.len())];
                    let reconf_idx = writes.len();
                    writes.push(SimWrite {
                        key: format!("s{seed}-wreconf"),
                        predicate: base.predicate,
                        object: base.object,
                        cardinality: base.cardinality,
                        scope: base.scope,
                        valid_from: later_date,
                        authority: base.authority,
                        groups: vec![vec![rev_i]],
                    });
                    reconfirmation_pair = Some((base_idx, reconf_idx));
                }
            }
        }
    }

    let mut retractions = Vec::new();
    let mut edges = Vec::new();
    if !is_core {
        let mut lineage_counts: HashMap<(&str, &str, &str), usize> = HashMap::new();
        for w in &writes {
            *lineage_counts.entry((w.scope, w.predicate, w.object)).or_insert(0) += 1;
        }
        let unambiguous_writes: Vec<usize> = writes
            .iter()
            .enumerate()
            .filter(|(_, w)| lineage_counts[&(w.scope, w.predicate, w.object)] == 1)
            .map(|(i, _)| i)
            .collect();
        if rng.chance(1, 3) && !unambiguous_writes.is_empty() {
            retractions.push(unambiguous_writes[rng.usize(unambiguous_writes.len())]);
        }
        let edge_count = rng.usize(3);
        for _ in 0..edge_count {
            if unambiguous_writes.len() < 2 {
                break;
            }
            let from_write = unambiguous_writes[rng.usize(unambiguous_writes.len())];
            let mut to_write = unambiguous_writes[rng.usize(unambiguous_writes.len())];
            if to_write == from_write {
                to_write = unambiguous_writes[(rng.usize(unambiguous_writes.len() - 1) + 1) % unambiguous_writes.len()];
            }
            if to_write == from_write {
                continue;
            }
            edges.push(SimEdge {
                from_write,
                to_write,
                edge_type: EDGE_TYPES[rng.usize(EDGE_TYPES.len())],
            });
        }
    }

    Scenario {
        is_core,
        revs,
        writes,
        retractions,
        edges,
        reconfirmation_pair,
    }
}

type RecordedAssertion = (String, Vec<Vec<String>>);

struct Materialized {
    store: Store,
    _dir: tempfile::TempDir,
    db_path: std::path::PathBuf,
    write_fact_ids: Vec<String>,
    /// Durable `facts.authority` assigned at row creation (first write for that `fact_id`).
    fact_authority: HashMap<String, i64>,
    /// Per fact_id: all written assertions `(valid_from, support_groups_of_rev_ids)`.
    assertions_by_fact: HashMap<String, Vec<RecordedAssertion>>,
    /// Revisions marked revoked in the store.
    revoked_revs: HashSet<String>,
    /// Timelessly openable revisions in this materialized store.
    openable_revs: HashSet<String>,
    /// Facts for which every single written support revision was revoked.
    exclusively_revoked_facts: HashSet<String>,
    /// Stable semantic identity of each durable fact row. A fact row never
    /// changes object/scope/predicate after creation, even when later
    /// reconfirmation assertions merge into it.
    fact_identity: HashMap<String, (String, String, String, String)>, // fact_id -> (predicate, object, scope, cardinality)
    /// Successfully installed truth-affecting edges as
    /// `(from_fact_id, to_fact_id, edge_type)`.
    installed_edges: Vec<(String, String, String)>,
    installed_edge_count: usize,
    installed_depends_on: usize,
    installed_corrects: usize,
    installed_contradicts: usize,
    retracted_facts: HashSet<String>,
}

fn materialize(sc: &Scenario, write_order: &[usize], on_disk: bool) -> Materialized {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("inv.db");
    let mut store = Store::open(&db_path).unwrap();
    // Test-only speed optimization for ephemeral stores: use in-memory
    // rollback journaling when this handle won't be reopened from disk; keep
    // real on-disk WAL for restart-invariance stores.
    if on_disk {
        store.conn.execute_batch("PRAGMA synchronous = OFF;").unwrap();
    } else {
        store.conn.execute_batch("PRAGMA journal_mode = MEMORY; PRAGMA synchronous = OFF;").unwrap();
    }

    // Phase 1: import base evidence revisions (active during fact writes).
    let mut rev_passages: Vec<(String, String)> = vec![(String::new(), String::new()); sc.revs.len()];
    for (i, rev) in sc.revs.iter().enumerate() {
        if rev.is_later_lifecycle {
            continue;
        }
        let mut me = entry(&rev.id, &rev.article, "alpha", "2026-01-01");
        me.effective_from = rev.effective_from.map(str::to_string);
        me.effective_until = rev.effective_until.map(str::to_string);
        me.supersedes = rev.supersedes.clone();
        me.scope = rev.supersede_scope.to_string();
        me.supersede_mode = rev.supersede_mode.to_string();
        me.supports = rev.supports.clone();
        imp(&mut store, me, &rev.text);
        rev_passages[i] = passage(&store, &rev.id);
    }

    // Phase 2: write facts in the requested order.
    let mut write_fact_ids = vec![String::new(); sc.writes.len()];
    let mut fact_authority: HashMap<String, i64> = HashMap::new();
    let mut fact_identity: HashMap<String, (String, String, String, String)> = HashMap::new();
    let mut assertions_by_fact: HashMap<String, Vec<RecordedAssertion>> = HashMap::new();
    let mut fact_all_revs: HashMap<String, HashSet<String>> = HashMap::new();
    for &wi in write_order {
        let w = &sc.writes[wi];
        let support_groups: Vec<Vec<FactSupportInput>> = w
            .groups
            .iter()
            .map(|g| {
                g.iter()
                    .map(|&ri| {
                        let (pid, ptext) = &rev_passages[ri];
                        support(pid, ptext, &sc.revs[ri].text)
                    })
                    .collect()
            })
            .collect();
        let mut s = spec(&w.key, w.object, w.cardinality, w.valid_from, vec![]);
        s.predicate = w.predicate.to_string();
        s.scope = w.scope.to_string();
        s.authority = w.authority;
        s.support_groups = support_groups;
        let fid = upsert_fact(&mut store, &s).unwrap().fact_id;
        fact_authority.entry(fid.clone()).or_insert(w.authority);
        fact_identity
            .entry(fid.clone())
            .or_insert_with(|| (w.predicate.to_string(), w.object.to_string(), w.scope.to_string(), w.cardinality.to_string()));
        let rev_groups: Vec<Vec<String>> = w
            .groups
            .iter()
            .map(|g| g.iter().map(|&ri| sc.revs[ri].id.clone()).collect())
            .collect();
        for g in &rev_groups {
            for r in g {
                fact_all_revs.entry(fid.clone()).or_default().insert(r.clone());
            }
        }
        assertions_by_fact
            .entry(fid.clone())
            .or_default()
            .push((w.valid_from.to_string(), rev_groups));
        write_fact_ids[wi] = fid;
    }

    // Phase 3: import later superseding revisions (single-hop, transitive,
    // windowed), then apply revocations, retractions, and edges.
    for (i, rev) in sc.revs.iter().enumerate() {
        if !rev.is_later_lifecycle {
            continue;
        }
        let mut me = entry(&rev.id, &rev.article, "alpha", "2026-01-01");
        me.effective_from = rev.effective_from.map(str::to_string);
        me.effective_until = rev.effective_until.map(str::to_string);
        me.supersedes = rev.supersedes.clone();
        me.scope = rev.supersede_scope.to_string();
        me.supersede_mode = rev.supersede_mode.to_string();
        me.supports = rev.supports.clone();
        imp(&mut store, me, &rev.text);
        rev_passages[i] = passage(&store, &rev.id);
    }

    let mut revoked_revs = HashSet::new();
    for rev in &sc.revs {
        if rev.revoked {
            revoke(&store, &rev.id, "alpha").unwrap();
            revoked_revs.insert(rev.id.clone());
        }
    }

    let mut retracted_facts = HashSet::new();
    for &wi in &sc.retractions {
        let fid = &write_fact_ids[wi];
        retracted_facts.insert(fid.clone());
        crate::facts::feedback::submit_belief_feedback(
            &mut store,
            "alpha",
            fid,
            "retract",
            None,
            None,
            vec![],
            vec![],
            "soak-retract",
            "tester",
        )
        .unwrap();
    }

    let mut installed_edges = Vec::new();
    for e in &sc.edges {
        let from_id = &write_fact_ids[e.from_write];
        let to_id = &write_fact_ids[e.to_write];
        if from_id == to_id {
            continue;
        }
        // Ignore domain-validation rejections on random self-contradicting edges
        // (e.g., cycles or duplicates); valid edges are installed normally.
        if edges::upsert_fact_edge(
            &mut store,
            &edges::FactEdgeSpec {
                project: "alpha".into(),
                from_fact_id: from_id.clone(),
                to_fact_id: to_id.clone(),
                edge_type: e.edge_type.into(),
                revision: String::new(),
            },
        ).is_ok() {
            installed_edges.push((from_id.clone(), to_id.clone(), e.edge_type.to_string()));
        }
    }

    let installed_edge_count = installed_edges.len();
    let installed_depends_on = installed_edges.iter().filter(|(_, _, kind)| kind == "depends_on").count();
    let installed_corrects = installed_edges.iter().filter(|(_, _, kind)| kind == "corrects").count();
    let installed_contradicts = installed_edges.iter().filter(|(_, _, kind)| kind == "contradicts").count();
    let exclusively_revoked_facts = fact_all_revs
        .into_iter()
        .filter(|(_, revs)| !revs.is_empty() && revs.iter().all(|r| revoked_revs.contains(r)))
        .map(|(fid, _)| fid)
        .collect();
    let openable_revs: HashSet<String> = sc
        .revs
        .iter()
        .filter(|r| {
            store
                .open_citation_for_projects(&crate::citation::token_for(&format!("{}#p1", r.id)), &projects())
                .unwrap()
                .is_some()
        })
        .map(|r| r.id.clone())
        .collect();

    Materialized {
        store,
        _dir: dir,
        db_path,
        write_fact_ids,
        fact_authority,
        assertions_by_fact,
        revoked_revs,
        openable_revs,
        exclusively_revoked_facts,
        fact_identity,
        installed_edges,
        installed_edge_count,
        installed_depends_on,
        installed_corrects,
        installed_contradicts,
        retracted_facts,
    }
}

fn tl(store: &Store, predicate: Option<&str>, scope: &str, from: Option<&str>, to: Option<&str>, as_of: &str) -> MemoryTimelineResponse {
    memory_timeline_snapshot(
        store,
        &projects(),
        &MemoryTimelineRequest {
            subject: "Alice".into(),
            predicate: predicate.map(str::to_string),
            scope: scope.into(),
            from: from.map(str::to_string),
            to: to.map(str::to_string),
            as_of: as_of.into(),
            limit: 200,
        },
    )
    .unwrap()
    .resolve()
    .unwrap()
}

fn df(store: &Store, since: &str, until: &str, predicate: Option<&str>, scope: &str) -> MemoryDiffResponse {
    memory_diff_snapshot(
        store,
        &projects(),
        &MemoryDiffRequest {
            since: since.into(),
            until: until.into(),
            subject: Some("Alice".into()),
            predicate: predicate.map(str::to_string),
            scope: scope.into(),
            limit: 200,
        },
    )
    .unwrap()
    .resolve()
    .unwrap()
}

// ---------- Independent brute-force reference evaluator ----------

fn ref_temporal_ok(rev: &SimRev, as_of: &str) -> bool {
    if let Some(f) = rev.effective_from {
        if f > as_of {
            return false;
        }
    }
    if let Some(u) = rev.effective_until {
        // Matches documented calendar-date bound: effective_until is inclusive on bare dates.
        if u < as_of {
            return false;
        }
    }
    true
}

fn ref_supersedes_in_scope(rev: &SimRev, query_scope: &str) -> bool {
    if rev.supersede_mode == "full" || rev.supersede_scope.is_empty() {
        return true;
    }
    !query_scope.is_empty() && rev.supersede_scope.eq_ignore_ascii_case(query_scope)
}

fn ref_eligible_revs(sc: &Scenario, as_of: &str, query_scope: &str) -> HashSet<String> {
    let by_id: HashMap<&str, &SimRev> = sc.revs.iter().map(|r| (r.id.as_str(), r)).collect();
    // Build reverse supersession edges (target -> active supersessors in scope).
    let mut active_supersessors: HashMap<&str, Vec<&str>> = HashMap::new();
    for rev in &sc.revs {
        if rev.revoked || !ref_temporal_ok(rev, as_of) || !ref_supersedes_in_scope(rev, query_scope) {
            continue;
        }
        if let Some(target) = rev.supersedes.as_deref() {
            active_supersessors.entry(target).or_default().push(rev.id.as_str());
        }
    }
    let mut cache: HashMap<&str, bool> = HashMap::new();
    let mut out = HashSet::new();
    for rev in &sc.revs {
        if rev.revoked || !ref_temporal_ok(rev, as_of) {
            continue;
        }
        let mut visiting = HashSet::new();
        if ref_is_superseded(&rev.id, &active_supersessors, &by_id, as_of, query_scope, &mut visiting, &mut cache) {
            continue;
        }
        // Claim revision support chain must also be grounded in eligible revisions.
        let mut ok = true;
        for s in &rev.supports {
            if !ref_support_ok(s, &active_supersessors, &by_id, as_of, query_scope, &mut cache) {
                ok = false;
                break;
            }
        }
        if ok {
            out.insert(rev.id.clone());
        }
    }
    out
}

fn ref_is_superseded<'a>(
    id: &'a str,
    active_supersessors: &HashMap<&'a str, Vec<&'a str>>,
    rev_map: &HashMap<&'a str, &'a SimRev>,
    as_of: &str,
    query_scope: &str,
    visiting: &mut HashSet<&'a str>,
    cache: &mut HashMap<&'a str, bool>,
) -> bool {
    if let Some(&v) = cache.get(id) {
        return v;
    }
    if !visiting.insert(id) {
        return false;
    }
    let mut sup = false;
    if active_supersessors.contains_key(id) {
        sup = true;
    } else {
        for r in rev_map.values() {
            if r.supersedes.as_deref() == Some(id)
                && ref_supersedes_in_scope(r, query_scope)
                && ((!r.revoked && ref_temporal_ok(r, as_of))
                    || ref_is_superseded(&r.id, active_supersessors, rev_map, as_of, query_scope, visiting, cache))
            {
                sup = true;
                break;
            }
        }
    }
    visiting.remove(id);
    cache.insert(id, sup);
    sup
}

fn ref_support_ok<'a>(
    id: &'a str,
    active_supersessors: &HashMap<&'a str, Vec<&'a str>>,
    by_id: &HashMap<&'a str, &'a SimRev>,
    as_of: &str,
    query_scope: &str,
    cache: &mut HashMap<&'a str, bool>,
) -> bool {
    let Some(rev) = by_id.get(id) else { return false };
    if rev.revoked || !ref_temporal_ok(rev, as_of) {
        return false;
    }
    let mut visiting = HashSet::new();
    if ref_is_superseded(id, active_supersessors, by_id, as_of, query_scope, &mut visiting, cache) {
        return false;
    }
    rev.supports
        .iter()
        .all(|s| ref_support_ok(s, active_supersessors, by_id, as_of, query_scope, cache))
}

/// Timeless reference openability: matches `open_citation_for_projects` —
/// revision is not revoked, and every support link (recursively) is not
/// revoked and not superseded by any non-revoked revision.
fn ref_openable_revs(sc: &Scenario) -> HashSet<String> {
    let by_id: HashMap<&str, &SimRev> = sc.revs.iter().map(|r| (r.id.as_str(), r)).collect();
    let mut timelessly_superseded: HashSet<&str> = HashSet::new();
    for rev in &sc.revs {
        if !rev.revoked && (rev.supersede_mode == "full" || rev.supersede_scope.is_empty()) {
            let mut visited: HashSet<&str> = HashSet::new();
            let mut cur = rev.supersedes.as_deref();
            while let Some(t) = cur {
                if !visited.insert(t) {
                    break;
                }
                timelessly_superseded.insert(t);
                cur = by_id
                    .get(t)
                    .filter(|p| p.supersede_mode == "full" || p.supersede_scope.is_empty())
                    .and_then(|p| p.supersedes.as_deref());
            }
        }
    }
    fn support_grounded<'a>(
        id: &'a str,
        by_id: &HashMap<&'a str, &'a SimRev>,
        sup: &HashSet<&'a str>,
        visiting: &mut HashSet<&'a str>,
    ) -> bool {
        let Some(rev) = by_id.get(id) else { return false };
        if rev.revoked || sup.contains(id) {
            return false;
        }
        if !visiting.insert(id) {
            return false;
        }
        let ok = rev.supports.iter().all(|s| support_grounded(s, by_id, sup, visiting));
        visiting.remove(id);
        ok
    }
    let mut out = HashSet::new();
    for rev in &sc.revs {
        if rev.revoked {
            continue;
        }
        let mut visiting = HashSet::new();
        if rev.supports.iter().all(|s| support_grounded(s, &by_id, &timelessly_superseded, &mut visiting)) {
            out.insert(rev.id.clone());
        }
    }
    out
}

/// Pointwise expected winning singleton `(raw_scope, object, status,
/// valid_from, valid_until)` set at `as_of` for clean core scenarios.
/// Runs purely over raw generated events + write-time `fact_id` identity
/// (never calling `truth.rs` or `verbs.rs`).
fn ref_singleton_winners_at(
    sc: &Scenario,
    write_fact_ids: &[String],
    eligible_revs: &HashSet<String>,
    openable_revs: &HashSet<String>,
    as_of: &str,
    query_scope: &str,
) -> BTreeSet<(String, String, String, String, Option<String>)> {
    // Independent semantic model of the singleton lane construction plus the
    // scoped pointwise overlay. It intentionally uses only generated writes
    // and write-order-independent object continuity — never truth.rs or
    // verbs.rs — but it must model the same public semantics: continuous
    // same-object reigns, monotonic authority steps, pointwise dominance, and
    // interval-bounded openable backing.
    struct LaneRun {
        raw_scope: &'static str,
        object: &'static str,
        valid_from: &'static str,
        valid_until: Option<&'static str>,
        authority_steps: Vec<(&'static str, i64)>,
        status: &'static str,
        run_assertions: Vec<usize>, // write indices
        fid: String,
    }
    #[derive(Clone)]
    struct IvWinner {
        object: &'static str,
        fid: String,
        original_fid: String,
    }
    struct Iv {
        start: &'static str,
        end: Option<&'static str>,
        max_auth: i64,
        winners: Vec<IvWinner>,
        conflicted: bool,
    }

    let write_has_openable = |wi: usize| -> bool {
        sc.writes[wi].groups.iter().any(|g| {
            !g.is_empty()
                && g.iter().all(|&ri| {
                    let id = &sc.revs[ri].id;
                    eligible_revs.contains(id) && openable_revs.contains(id)
                })
        })
    };
    let backing_in_interval = |run_assertions: &[usize], start: &str, end: Option<&str>| -> bool {
        run_assertions.iter().any(|&wi| {
            let w = &sc.writes[wi];
            w.valid_from >= start
                && w.valid_from <= as_of
                && end.is_none_or(|e| w.valid_from < e)
                && write_has_openable(wi)
        })
    };

    let mut by_scope: BTreeMap<&'static str, Vec<(usize, &SimWrite)>> = BTreeMap::new();
    for (wi, w) in sc.writes.iter().enumerate() {
        if !query_scope.is_empty() && !w.scope.is_empty() && !w.scope.eq_ignore_ascii_case(query_scope) {
            continue;
        }
        let eligible_assertion = w.groups.iter().any(|g| {
            !g.is_empty() && g.iter().all(|&ri| eligible_revs.contains(&sc.revs[ri].id))
        });
        if !eligible_assertion {
            continue;
        }
        by_scope.entry(w.scope).or_default().push((wi, w));
    }

    let mut lane_runs: Vec<LaneRun> = Vec::new();
    for (raw_scope, items) in by_scope {
        let mut by_epoch: BTreeMap<&'static str, Vec<(usize, &SimWrite)>> = BTreeMap::new();
        for item in items {
            by_epoch.entry(item.1.valid_from).or_default().push(item);
        }
        let epochs: Vec<(&'static str, Vec<(usize, &SimWrite)>)> = by_epoch.into_iter().collect();
        let mut ivs: Vec<Iv> = Vec::new();
        for (idx, (start, list)) in epochs.iter().enumerate() {
            let max_auth = list.iter().map(|(_, w)| w.authority).max().unwrap();
            let mut objects: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
            for &(wi, w) in list {
                if w.authority == max_auth {
                    objects.entry(w.object).or_default().push(write_fact_ids[wi].clone());
                }
            }
            let mut winners = Vec::new();
            for (object, mut fids) in objects {
                fids.sort();
                fids.dedup();
                let fid = fids[0].clone();
                winners.push(IvWinner { object, original_fid: fid.clone(), fid });
            }
            let end = epochs.get(idx + 1).map(|(d, _)| *d);
            let conflicted = winners.len() > 1;
            ivs.push(Iv { start, end, max_auth, winners, conflicted });
        }

        // Object continuity is semantic, not write-time-row shaped: adjacent
        // clean same-object winners canonicalize onto the earliest durable ID.
        for i in 1..ivs.len() {
            let can_coalesce = !ivs[i - 1].conflicted
                && !ivs[i].conflicted
                && ivs[i - 1].winners.len() == 1
                && ivs[i].winners.len() == 1
                && ivs[i - 1].winners[0].object == ivs[i].winners[0].object
                && ivs[i - 1].winners[0].fid != ivs[i].winners[0].fid;
            if can_coalesce {
                let canonical = ivs[i - 1].winners[0].fid.clone();
                ivs[i].winners[0].fid = canonical;
            }
        }

        let center_idx = ivs.iter().position(|iv| iv.start <= as_of && iv.end.is_none_or(|e| as_of < e));
        let mut participations: BTreeMap<(String, &'static str), Vec<usize>> = BTreeMap::new();
        for (i, iv) in ivs.iter().enumerate() {
            for winner in &iv.winners {
                participations
                    .entry((winner.fid.clone(), winner.object))
                    .or_default()
                    .push(i);
            }
        }

        for ((fid, object), parts) in participations {
            let mut runs: Vec<(usize, usize)> = Vec::new();
            if !parts.is_empty() {
                let mut first_pos = 0usize;
                for pos in 1..parts.len() {
                    let consecutive = parts[pos] == parts[pos - 1] + 1
                        && !ivs[parts[pos]].conflicted
                        && !ivs[parts[pos - 1]].conflicted;
                    if !consecutive {
                        runs.push((first_pos, pos - 1));
                        first_pos = pos;
                    }
                }
                runs.push((first_pos, parts.len() - 1));
            }

            for (first_pos, last_pos) in runs {
                let first = parts[first_pos];
                let last = parts[last_pos];
                if ivs[first].start > as_of {
                    continue;
                }
                let mut running = ivs[first].max_auth;
                let mut authority_steps = vec![(ivs[first].start, running)];
                for &p in parts[first_pos..=last_pos].iter().skip(1) {
                    if ivs[p].start > as_of {
                        continue;
                    }
                    if ivs[p].max_auth > running {
                        running = ivs[p].max_auth;
                        authority_steps.push((ivs[p].start, running));
                    }
                }

                let contains_center = center_idx.is_some_and(|center| (first..=last).contains(&center));
                let status = if contains_center {
                    let center = center_idx.expect("contains_center implies center");
                    if ivs[center].conflicted {
                        "conflicted"
                    } else if ivs[last].end.is_some() {
                        "superseded"
                    } else {
                        "active"
                    }
                } else {
                    "superseded"
                };

                // Evidence provenance belongs to every original durable row
                // coalesced into this canonical object-continuity run.
                let run_start = ivs[first].start;
                let run_end = ivs[last].end;
                let mut fid_set: HashSet<&str> = HashSet::new();
                for iv in &ivs[first..=last] {
                    if let Some(winner) = iv.winners.iter().find(|w| w.object == object && w.fid == fid) {
                        fid_set.insert(winner.original_fid.as_str());
                    }
                }
                fid_set.insert(fid.as_str());
                let mut run_assertions = Vec::new();
                for (wi, w) in sc.writes.iter().enumerate() {
                    if fid_set.contains(write_fact_ids[wi].as_str()) && w.valid_from <= as_of {
                        run_assertions.push(wi);
                    }
                }
                lane_runs.push(LaneRun {
                    raw_scope,
                    object,
                    valid_from: run_start,
                    valid_until: run_end,
                    authority_steps,
                    status,
                    run_assertions,
                    fid: fid.clone(),
                });
            }
        }
    }

    if query_scope.is_empty() {
        // Unscoped reads are independent case-exact lanes: no overlay and no
        // authority-step fragmentation. Only rows containing as_of matter for
        // the reference comparison.
        let mut out = BTreeSet::new();
        for run in &lane_runs {
            let active_at = run.valid_from <= as_of && run.valid_until.is_none_or(|e| as_of < e);
            if !active_at {
                continue;
            }
            if backing_in_interval(&run.run_assertions, run.valid_from, run.valid_until) {
                out.insert((
                    run.raw_scope.to_string(),
                    run.object.to_string(),
                    run.status.to_string(),
                    run.valid_from.to_string(),
                    run.valid_until.map(str::to_string),
                ));
            }
        }
        return out;
    }

    #[derive(Clone)]
    struct StepCandidate {
        raw_scope: &'static str,
        object: &'static str,
        fid: String,
        start: &'static str,
        end: Option<&'static str>,
        dominance_start: &'static str,
        reign_start: &'static str,
        authority: i64,
        exact_scope: bool,
        status: &'static str,
        run_assertions: Vec<usize>,
    }

    fn step_active(candidate: &StepCandidate, epoch: &str) -> bool {
        candidate.start <= epoch && candidate.end.is_none_or(|end| epoch < end)
    }

    let mut candidates: Vec<StepCandidate> = Vec::new();
    for run in &lane_runs {
        for (i, (step_start, authority)) in run.authority_steps.iter().enumerate() {
            let end = if i + 1 < run.authority_steps.len() {
                Some(run.authority_steps[i + 1].0)
            } else {
                run.valid_until
            };
            candidates.push(StepCandidate {
                raw_scope: run.raw_scope,
                object: run.object,
                fid: run.fid.clone(),
                start: step_start,
                end,
                dominance_start: run.valid_from,
                reign_start: run.valid_from,
                authority: *authority,
                exact_scope: !run.raw_scope.is_empty() && run.raw_scope.eq_ignore_ascii_case(query_scope),
                status: run.status,
                run_assertions: run.run_assertions.clone(),
            });
        }
    }

    let mut boundaries: Vec<&'static str> = Vec::new();
    for candidate in &candidates {
        if candidate.start > as_of {
            continue;
        }
        boundaries.push(candidate.start);
        if let Some(end) = candidate.end {
            if end <= as_of {
                boundaries.push(end);
            }
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    if boundaries.is_empty() {
        return BTreeSet::new();
    }
    let mut ranges: Vec<(&'static str, Option<&'static str>)> = boundaries
        .windows(2)
        .map(|w| (w[0], Some(w[1])))
        .collect();
    let last_boundary = *boundaries.last().expect("non-empty boundaries");
    if candidates.iter().any(|candidate| step_active(candidate, last_boundary)) {
        ranges.push((last_boundary, None));
    }

    struct WonSegment {
        start: &'static str,
        end: Option<&'static str>,
        winners: Vec<usize>,
        conflicted: bool,
    }
    let mut segments: Vec<WonSegment> = Vec::new();
    for (start, end) in ranges {
        let active: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| step_active(candidate, start))
            .map(|(index, _)| index)
            .collect();
        if active.is_empty() {
            continue;
        }
        let dominance = |index: usize| {
            let candidate = &candidates[index];
            (candidate.dominance_start, candidate.authority, u8::from(candidate.exact_scope))
        };
        let best = active.iter().map(|&index| dominance(index)).max().expect("active segment");
        let mut winners: Vec<usize> = active
            .into_iter()
            .filter(|&index| dominance(index) == best)
            .collect();
        winners.sort_unstable();
        let distinct_objects: HashSet<&str> = winners.iter().map(|&index| candidates[index].object).collect();
        let conflicted = distinct_objects.len() > 1
            || winners.iter().any(|&index| candidates[index].status == "conflicted");
        if let Some(previous) = segments.last_mut() {
            if previous.winners.len() == 1
                && winners.len() == 1
                && previous.end == Some(start)
                && candidates[previous.winners[0]].fid == candidates[winners[0]].fid
                && candidates[previous.winners[0]].raw_scope == candidates[winners[0]].raw_scope
            {
                previous.winners[0] = winners[0];
                previous.end = end;
                previous.conflicted |= conflicted;
                continue;
            }
        }
        segments.push(WonSegment { start, end, winners, conflicted });
    }

    let mut out = BTreeSet::new();
    for segment in &segments {
        let covers_as_of = segment.start <= as_of && segment.end.is_none_or(|end| as_of < end);
        if !covers_as_of {
            continue;
        }
        for &winner in &segment.winners {
            let candidate = &candidates[winner];
            let has_scheduled_future_successor = segment.end.is_none()
                && candidate.end.is_some_and(|end| end > as_of);
            let (status, valid_until) = if has_scheduled_future_successor {
                let status = if segment.conflicted {
                    "conflicted"
                } else if candidate.status == "superseded" {
                    "superseded"
                } else {
                    "active"
                };
                (status, candidate.end)
            } else {
                let status = if segment.conflicted { "conflicted" } else { "active" };
                (status, None)
            };
            let has_exact = backing_in_interval(&candidate.run_assertions, segment.start, segment.end);
            let has_backing = has_exact
                || (candidate.reign_start < segment.start
                    && backing_in_interval(&candidate.run_assertions, candidate.reign_start, segment.end));
            if has_backing {
                out.insert((
                    candidate.raw_scope.to_string(),
                    candidate.object.to_string(),
                    status.to_string(),
                    segment.start.to_string(),
                    valid_until.map(str::to_string),
                ));
            }
        }
    }
    out
}

fn open_and_verify_token<'a>(
    store: &Store,
    revoked_revs: &HashSet<String>,
    tok: &str,
    ctx: &str,
    seed: u64,
    cache: &'a mut HashMap<String, String>,
) -> &'a str {
    if !cache.contains_key(tok) {
        let opened = store
            .open_citation_for_projects(tok, &projects())
            .unwrap_or_else(|e| panic!("seed={seed} {ctx}: open_citation error for {tok}: {e}"));
        let open = opened.unwrap_or_else(|| panic!("seed={seed} {ctx}: unopenable citation {tok}"));
        assert!(
            !revoked_revs.contains(&open.revision),
            "seed={seed} {ctx}: revoked revision {} surfaced via citation {tok}",
            open.revision
        );
        cache.insert(tok.to_string(), open.revision);
    }
    cache.get(tok).unwrap().as_str()
}

/// Assertion sources that may legitimately back a coalesced singleton winner.
/// F11 unions only edge-free rows with the exact same semantic value identity;
/// retracted rows never contribute. This is used solely to validate interval
/// provenance — the reference model above independently checks the timeline shape.
fn provenance_assertions<'a>(
    mat: &'a Materialized,
    fact_id: &str,
    predicate: &str,
    object: &str,
    scope: &str,
    cardinality: &str,
) -> Vec<&'a RecordedAssertion> {
    let edge_incident = |fid: &str| {
        mat.installed_edges
            .iter()
            .any(|(from, to, _edge_type)| from == fid || to == fid)
    };
    let coalescible = |fid: &str| {
        mat.fact_identity.get(fid).is_some_and(|id| {
            id == &(predicate.to_string(), object.to_string(), scope.to_string(), cardinality.to_string())
        }) && !edge_incident(fid)
            && !mat.retracted_facts.contains(fid)
    };
    let include_other_rows = cardinality == "single"
        && !edge_incident(fact_id)
        && !mat.retracted_facts.contains(fact_id);
    let mut out = Vec::new();
    for (fid, assertions) in &mat.assertions_by_fact {
        if fid == fact_id || (include_other_rows && coalescible(fid)) {
            out.extend(assertions.iter());
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn check_timeline_invariants(
    mat: &Materialized,
    res: &MemoryTimelineResponse,
    scope: &str,
    as_of: &str,
    seed: u64,
    open_cache: &mut HashMap<String, String>,
) {
    let ctx = format!("timeline(scope={scope:?}, as_of={as_of})");
    let eligible = if res.entries.is_empty() {
        HashMap::new()
    } else {
        crate::store::eligible_revisions(&mat.store, &projects(), as_of, scope).unwrap()
    };
    for e in &res.entries {
        assert!(
            !mat.exclusively_revoked_facts.contains(&e.fact_id),
            "seed={seed} {ctx}: exclusively revoked fact {} appeared in {e:?}",
            e.fact_id
        );
        if let Some(sup_id) = e.supersedes_fact_id.as_deref() {
            assert!(
                !mat.exclusively_revoked_facts.contains(sup_id),
                "seed={seed} {ctx}: exclusively revoked fact {sup_id} appeared as supersedes_fact_id in {e:?}"
            );
        }
        assert!(!e.citations.is_empty(), "seed={seed} {ctx}: empty citations on timeline entry {e:?}");

        // Interval provenance mirrors timeline citation resolution exactly:
        // prefer complete openable groups inside [valid_from, valid_until);
        // only when that interval has no openable backing may a scoped
        // continuation fall back to its continuous reign start, still strictly
        // before valid_until. This both permits genuine resumptions (F8 seed
        // 3885) and rejects later evidence leaking backward.
        let assertions = provenance_assertions(mat, &e.fact_id, &e.predicate, &e.object, &e.scope, &e.slot_cardinality);
        assert!(
            !assertions.is_empty(),
            "seed={seed} {ctx}: unknown fact_id {}",
            e.fact_id
        );
        let in_exact_interval = |vf: &str| {
            vf >= e.valid_from.as_str()
                && vf <= as_of
                && e.valid_until.as_deref().is_none_or(|vu| vf < vu)
        };
        let exact_interval_has_openable_backing = assertions.iter().any(|(vf, groups)| {
            in_exact_interval(vf.as_str())
                && groups.iter().any(|g| {
                    !g.is_empty()
                        && g.iter().all(|r| {
                            eligible.contains_key(r.as_str()) && mat.openable_revs.contains(r.as_str())
                        })
                })
        });
        let resumption_run_start = if !scope.is_empty() && e.slot_cardinality == "single" {
            let mut lane_events: Vec<(&str, &str)> = Vec::new();
            for (fid, fact_assertions) in &mat.assertions_by_fact {
                if mat.retracted_facts.contains(fid) {
                    continue;
                }
                let Some((predicate, _object, fact_scope, cardinality)) = mat.fact_identity.get(fid) else { continue };
                if predicate != &e.predicate || fact_scope != &e.scope || cardinality != &e.slot_cardinality {
                    continue;
                }
                for (vf, groups) in fact_assertions {
                    if vf.as_str() > e.valid_from.as_str()
                        || vf.as_str() > as_of
                        || !groups.iter().any(|g| {
                            !g.is_empty() && g.iter().all(|r| eligible.contains_key(r.as_str()))
                        })
                    {
                        continue;
                    }
                    lane_events.push((vf.as_str(), mat.fact_identity[fid].1.as_str()));
                }
            }
            lane_events.sort();
            let mut current_object: Option<&str> = None;
            let mut current_is_conflicted = false;
            let mut run_start: Option<&str> = None;
            let mut i = 0usize;
            while i < lane_events.len() {
                let vf = lane_events[i].0;
                let mut objects = HashSet::new();
                while i < lane_events.len() && lane_events[i].0 == vf {
                    objects.insert(lane_events[i].1);
                    i += 1;
                }
                if objects.len() == 1 && objects.contains(e.object.as_str()) {
                    // A clean interval continues only a clean immediately
                    // preceding reign of the same object. A conflict is a hard
                    // truth boundary even when the same object survives it.
                    if current_object != Some(e.object.as_str()) || current_is_conflicted {
                        run_start = Some(vf);
                    }
                    current_object = Some(e.object.as_str());
                    current_is_conflicted = false;
                } else if objects.len() > 1 && objects.contains(e.object.as_str()) {
                    // The conflicted interval itself opens a new reign. It is
                    // intentionally a hard boundary in both directions, but
                    // evidence from that same conflicted reign remains valid
                    // provenance when scoped-overlay clipping later fragments
                    // its display interval at an unrelated boundary.
                    run_start = Some(vf);
                    current_object = Some(e.object.as_str());
                    current_is_conflicted = true;
                } else {
                    current_object = None;
                    current_is_conflicted = false;
                    run_start = None;
                }
            }
            if current_object == Some(e.object.as_str()) { run_start } else { None }
        } else {
            None
        };
        let use_scoped_reign_fallback = !exact_interval_has_openable_backing && resumption_run_start.is_some();
        let valid_revs: HashSet<&str> = assertions
            .iter()
            .filter(|(vf, _)| {
                if use_scoped_reign_fallback {
                    resumption_run_start.is_none_or(|start| vf.as_str() >= start)
                        && vf.as_str() <= as_of
                        && e.valid_until.as_deref().is_none_or(|vu| vf.as_str() < vu)
                } else {
                    in_exact_interval(vf.as_str())
                }
            })
            .flat_map(|(_, groups)| {
                groups
                    .iter()
                    .filter(|g| {
                        !g.is_empty()
                            && g.iter().all(|r| {
                                eligible.contains_key(r.as_str()) && mat.openable_revs.contains(r.as_str())
                            })
                    })
                    .flat_map(|g| g.iter().map(String::as_str))
            })
            .collect();
        for tok in &e.citations {
            let rev = open_and_verify_token(&mat.store, &mat.revoked_revs, tok, &ctx, seed, open_cache);
            assert!(
                valid_revs.contains(rev),
                "seed={seed} {ctx}: citation {tok} -> {rev} not from complete eligible assertion in [{}, {:?}): entry={e:?}, valid_revs={valid_revs:?}",
                e.valid_from,
                e.valid_until
            );
        }
    }

    // Zero singleton overlap in scoped timelines for non-conflicted intervals.
    if !scope.is_empty() {
        let mut by_slot: BTreeMap<(&str, &str, &str), Vec<&TimelineEntry>> = BTreeMap::new();
        for e in &res.entries {
            if e.slot_cardinality == "single" && e.status != "conflicted" {
                by_slot
                    .entry((e.project.as_str(), e.subject_entity_id.as_str(), e.predicate.as_str()))
                    .or_default()
                    .push(e);
            }
        }
        for (slot, rows) in by_slot {
            for i in 0..rows.len() {
                for j in (i + 1)..rows.len() {
                    let a = rows[i];
                    let b = rows[j];
                    let a_before_b = a.valid_until.as_deref().is_some_and(|u| u <= b.valid_from.as_str());
                    let b_before_a = b.valid_until.as_deref().is_some_and(|u| u <= a.valid_from.as_str());
                    let closed_historical_conflict = a.status == "superseded"
                        && b.status == "superseded"
                        && a.valid_from == b.valid_from
                        && a.valid_until == b.valid_until
                        && a.object != b.object;
                    // Case-variant scopes (e.g. PROD and prod) holding the exact
                    // same object value from the same onset are equal-dominance
                    // corroboration, not a conflict or a partial overlap — each
                    // lane preserves its own future successor boundary (F5).
                    let case_variant_corroboration = a.scope != b.scope
                        && a.scope.eq_ignore_ascii_case(&b.scope)
                        && a.object == b.object
                        && a.valid_from == b.valid_from;
                    assert!(
                        a_before_b || b_before_a || closed_historical_conflict || case_variant_corroboration,
                        "seed={seed} {ctx}: overlapping non-conflicted singleton intervals in slot {slot:?}: a={a:?}, b={b:?}"
                    );
                }
            }
        }
    }
}

struct DiffCheckCtx<'a> {
    since: &'a str,
    until: &'a str,
    scope: &'a str,
    eligible_since: &'a HashMap<String, crate::store::RevisionMeta>,
    eligible_until: &'a HashMap<String, crate::store::RevisionMeta>,
    seed: u64,
}

fn check_diff_fact_invariants(
    mat: &Materialized,
    fact: &DiffFact,
    is_before_or_removed: bool,
    dc: &DiffCheckCtx<'_>,
    open_cache: &mut HashMap<String, String>,
) {
    let ctx = format!("diff(since={}, until={}, scope={:?})", dc.since, dc.until, dc.scope);
    assert!(
        !mat.exclusively_revoked_facts.contains(&fact.fact_id),
        "seed={} {ctx}: exclusively revoked fact {} appeared in {fact:?}",
        dc.seed,
        fact.fact_id
    );
    assert_eq!(
        fact.evidence_withdrawn,
        fact.citations.is_empty(),
        "seed={} {ctx}: evidence_withdrawn flag mismatch on {fact:?}",
        dc.seed
    );
    for tok in &fact.citations {
        open_and_verify_token(&mat.store, &mat.revoked_revs, tok, &ctx, dc.seed, open_cache);
    }
    if is_before_or_removed && !fact.citations.is_empty() {
        // Every emitted before/removed citation must belong to a complete
        // support group eligible at since, eligible at until, AND openable.
        let assertions = provenance_assertions(mat, &fact.fact_id, &fact.predicate, &fact.object, &fact.scope, &fact.slot_cardinality);
        let allowed_revs: HashSet<&str> = assertions
            .iter()
            .filter(|(vf, _)| {
                vf.as_str() <= dc.since
                    && (fact.slot_cardinality != "single"
                        || (vf.as_str() >= fact.valid_from.as_str()
                            && fact.valid_until.as_deref().is_none_or(|vu| vf.as_str() < vu)))
            })
            .flat_map(|(_, groups)| {
                groups
                    .iter()
                    .filter(|g| {
                        !g.is_empty()
                            && g.iter().all(|r| {
                                dc.eligible_since.contains_key(r.as_str())
                                    && dc.eligible_until.contains_key(r.as_str())
                                    && mat.openable_revs.contains(r.as_str())
                            })
                    })
                    .flat_map(|g| g.iter().map(String::as_str))
            })
            .collect();
        for tok in &fact.citations {
            let rev = open_and_verify_token(&mat.store, &mat.revoked_revs, tok, &ctx, dc.seed, open_cache);
            assert!(
                allowed_revs.contains(rev),
                "seed={} {ctx}: before/removed citation {tok} -> {rev} not in since∩until complete groups {allowed_revs:?} for {fact:?}",
                dc.seed
            );
        }
    }
}

fn check_diff_invariants(
    mat: &Materialized,
    res: &MemoryDiffResponse,
    since: &str,
    until: &str,
    scope: &str,
    seed: u64,
    open_cache: &mut HashMap<String, String>,
) {
    let eligible_since = crate::store::eligible_revisions(&mat.store, &projects(), since, scope).unwrap();
    let eligible_until = crate::store::eligible_revisions(&mat.store, &projects(), until, scope).unwrap();
    let dc = DiffCheckCtx {
        since,
        until,
        scope,
        eligible_since: &eligible_since,
        eligible_until: &eligible_until,
        seed,
    };
    for tr in &res.updated {
        for f in &tr.before {
            check_diff_fact_invariants(mat, f, true, &dc, open_cache);
        }
        for f in &tr.after {
            check_diff_fact_invariants(mat, f, false, &dc, open_cache);
        }
    }
    for f in &res.added {
        check_diff_fact_invariants(mat, f, false, &dc, open_cache);
    }
    for f in &res.removed {
        check_diff_fact_invariants(mat, f, true, &dc, open_cache);
    }
}

#[derive(Default)]
struct Coverage {
    seeds_generated: AtomicU64,
    core_scenarios: AtomicU64,
    ref_comparisons_executed: AtomicU64,
    graph_scenarios: AtomicU64,
    depends_on_installed: AtomicU64,
    corrects_installed: AtomicU64,
    contradicts_installed: AtomicU64,
    retraction_scenarios: AtomicU64,
    authority_merges: AtomicU64,
    restart_comparisons: AtomicU64,
    write_order_comparisons: AtomicU64,
    graph_restart_and_order_comparisons: AtomicU64,
    retraction_restart_and_order_comparisons: AtomicU64,
    semantic_partition_comparisons: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default)]
struct CoverageSummary {
    seeds_generated: u64,
    core_scenarios: u64,
    ref_comparisons_executed: u64,
    graph_scenarios: u64,
    depends_on_installed: u64,
    corrects_installed: u64,
    contradicts_installed: u64,
    retraction_scenarios: u64,
    authority_merges: u64,
    restart_comparisons: u64,
    write_order_comparisons: u64,
    graph_restart_and_order_comparisons: u64,
    retraction_restart_and_order_comparisons: u64,
    semantic_partition_comparisons: u64,
}

impl Coverage {
    fn summary(&self) -> CoverageSummary {
        CoverageSummary {
            seeds_generated: self.seeds_generated.load(Ordering::Relaxed),
            core_scenarios: self.core_scenarios.load(Ordering::Relaxed),
            ref_comparisons_executed: self.ref_comparisons_executed.load(Ordering::Relaxed),
            graph_scenarios: self.graph_scenarios.load(Ordering::Relaxed),
            depends_on_installed: self.depends_on_installed.load(Ordering::Relaxed),
            corrects_installed: self.corrects_installed.load(Ordering::Relaxed),
            contradicts_installed: self.contradicts_installed.load(Ordering::Relaxed),
            retraction_scenarios: self.retraction_scenarios.load(Ordering::Relaxed),
            authority_merges: self.authority_merges.load(Ordering::Relaxed),
            restart_comparisons: self.restart_comparisons.load(Ordering::Relaxed),
            write_order_comparisons: self.write_order_comparisons.load(Ordering::Relaxed),
            graph_restart_and_order_comparisons: self.graph_restart_and_order_comparisons.load(Ordering::Relaxed),
            retraction_restart_and_order_comparisons: self.retraction_restart_and_order_comparisons.load(Ordering::Relaxed),
            semantic_partition_comparisons: self.semantic_partition_comparisons.load(Ordering::Relaxed),
        }
    }
}

impl CoverageSummary {
    fn print_and_assert(self, label: &str) {
        let expected_ref_comparisons = self.core_scenarios
            * CHECK_SCOPES.len() as u64
            * CHECK_DATES.len() as u64;
        eprintln!("{label} invariant coverage:");
        eprintln!("  seeds_generated                          {}", self.seeds_generated);
        eprintln!("  core_scenarios                           {}", self.core_scenarios);
        eprintln!("  ref_comparisons_executed                 {}", self.ref_comparisons_executed);
        eprintln!("  expected_ref_comparisons                 {}", expected_ref_comparisons);
        eprintln!("  graph_scenarios                          {}", self.graph_scenarios);
        eprintln!("  depends_on_installed                     {}", self.depends_on_installed);
        eprintln!("  corrects_installed                       {}", self.corrects_installed);
        eprintln!("  contradicts_installed                    {}", self.contradicts_installed);
        eprintln!("  retraction_scenarios                     {}", self.retraction_scenarios);
        eprintln!("  authority_merges                         {}", self.authority_merges);
        eprintln!("  restart_comparisons                      {}", self.restart_comparisons);
        eprintln!("  write_order_comparisons                  {}", self.write_order_comparisons);
        eprintln!("  graph_restart_and_order_comparisons      {}", self.graph_restart_and_order_comparisons);
        eprintln!("  retraction_restart_and_order_comparisons {}", self.retraction_restart_and_order_comparisons);
        eprintln!("  semantic_partition_comparisons           {}", self.semantic_partition_comparisons);
        assert_eq!(
            self.ref_comparisons_executed, expected_ref_comparisons,
            "{label}: executed reference comparisons differ from core_scenarios * scopes * dates"
        );
        for (name, value) in [
            ("seeds_generated", self.seeds_generated),
            ("core_scenarios", self.core_scenarios),
            ("ref_comparisons_executed", self.ref_comparisons_executed),
            ("graph_scenarios", self.graph_scenarios),
            ("depends_on_installed", self.depends_on_installed),
            ("corrects_installed", self.corrects_installed),
            ("contradicts_installed", self.contradicts_installed),
            ("retraction_scenarios", self.retraction_scenarios),
            ("authority_merges", self.authority_merges),
            ("restart_comparisons", self.restart_comparisons),
            ("write_order_comparisons", self.write_order_comparisons),
            ("graph_restart_and_order_comparisons", self.graph_restart_and_order_comparisons),
            ("retraction_restart_and_order_comparisons", self.retraction_restart_and_order_comparisons),
            ("semantic_partition_comparisons", self.semantic_partition_comparisons),
        ] {
            assert!(value > 0, "{label}: coverage counter {name} is zero");
        }
    }
}

type CanonicalTimelineRow = (
    String, // project
    String, // subject entity id
    String, // scope
    String, // predicate
    String, // object
    String, // fact semantics
    String, // slot cardinality
    String, // status
    String, // valid_from
    Option<String>, // valid_until
    BTreeSet<String>, // opened backing revisions
);

type CanonicalSemanticFact = (
    String, // scope
    String, // predicate
    String, // object
    String, // slot cardinality
    String, // fact semantics
    String, // status
    String, // valid_from
    Option<String>, // valid_until
    bool,   // evidence_withdrawn
    Option<String>, // removal_reason
    BTreeSet<String>, // opened backing revisions
);

type CanonicalDiff = (
    String, // status
    String, // since
    String, // until
    String, // scope
    usize,  // total_changes
    BTreeSet<(
        (String, String, String, String), // slot: project, subject, predicate, scope
        BTreeSet<CanonicalSemanticFact>,
        BTreeSet<CanonicalSemanticFact>,
    )>,
    BTreeSet<CanonicalSemanticFact>, // added
    BTreeSet<CanonicalSemanticFact>, // removed
);

fn opened_revision_set(
    store: &Store,
    revoked_revs: &HashSet<String>,
    tokens: &[String],
    cache: &mut HashMap<String, String>,
    seed: u64,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for token in tokens {
        let rev = open_and_verify_token(store, revoked_revs, token, "canonical semantic projection", seed, cache);
        out.insert(rev.to_string());
    }
    out
}

fn canonical_timeline_projection(
    store: &Store,
    revoked_revs: &HashSet<String>,
    res: &MemoryTimelineResponse,
    cache: &mut HashMap<String, String>,
    seed: u64,
) -> BTreeSet<CanonicalTimelineRow> {
    res.entries
        .iter()
        .map(|e| (
            e.project.clone(),
            e.subject_entity_id.clone(),
            e.scope.clone(),
            e.predicate.clone(),
            e.object.clone(),
            e.fact_semantics.clone(),
            e.slot_cardinality.clone(),
            e.status.clone(),
            e.valid_from.clone(),
            e.valid_until.clone(),
            opened_revision_set(store, revoked_revs, &e.citations, cache, seed),
        ))
        .collect()
}

fn canonical_diff_fact(
    store: &Store,
    revoked_revs: &HashSet<String>,
    fact: &DiffFact,
    cache: &mut HashMap<String, String>,
    seed: u64,
) -> CanonicalSemanticFact {
    (
        fact.scope.clone(),
        fact.predicate.clone(),
        fact.object.clone(),
        fact.slot_cardinality.clone(),
        fact.fact_semantics.clone(),
        fact.status.clone(),
        fact.valid_from.clone(),
        fact.valid_until.clone(),
        fact.evidence_withdrawn,
        fact.removal_reason.clone(),
        opened_revision_set(store, revoked_revs, &fact.citations, cache, seed),
    )
}

fn canonical_diff_projection(
    store: &Store,
    revoked_revs: &HashSet<String>,
    res: &MemoryDiffResponse,
    cache: &mut HashMap<String, String>,
    seed: u64,
) -> CanonicalDiff {
    let updated = res
        .updated
        .iter()
        .map(|tr| {
            let slot = (tr.project.clone(), tr.subject.clone(), tr.predicate.clone(), tr.scope.clone());
            let before = tr.before.iter().map(|f| canonical_diff_fact(store, revoked_revs, f, cache, seed)).collect();
            let after = tr.after.iter().map(|f| canonical_diff_fact(store, revoked_revs, f, cache, seed)).collect();
            (slot, before, after)
        })
        .collect();
    let added = res.added.iter().map(|f| canonical_diff_fact(store, revoked_revs, f, cache, seed)).collect();
    let removed = res.removed.iter().map(|f| canonical_diff_fact(store, revoked_revs, f, cache, seed)).collect();
    (res.status.clone(), res.since.clone(), res.until.clone(), res.scope.clone(), res.total_changes, updated, added, removed)
}

fn run_seed(seed: u64, check_order_and_restart: bool, coverage: &Coverage) {
    let sc = generate_scenario(seed);
    let default_order: Vec<usize> = (0..sc.writes.len()).collect();
    let mat = materialize(&sc, &default_order, check_order_and_restart);
    coverage.seeds_generated.fetch_add(1, Ordering::Relaxed);
    if sc.is_core {
        coverage.core_scenarios.fetch_add(1, Ordering::Relaxed);
    }
    if mat.installed_edge_count > 0 {
        coverage.graph_scenarios.fetch_add(1, Ordering::Relaxed);
    }
    coverage.depends_on_installed.fetch_add(mat.installed_depends_on as u64, Ordering::Relaxed);
    coverage.corrects_installed.fetch_add(mat.installed_corrects as u64, Ordering::Relaxed);
    coverage.contradicts_installed.fetch_add(mat.installed_contradicts as u64, Ordering::Relaxed);
    if !sc.retractions.is_empty() {
        coverage.retraction_scenarios.fetch_add(1, Ordering::Relaxed);
    }
    if sc.writes.iter().enumerate().any(|(i, w)| w.authority != mat.fact_authority[&mat.write_fact_ids[i]]) {
        coverage.authority_merges.fetch_add(1, Ordering::Relaxed);
    }
    let openable_revs = mat.openable_revs.clone();
    // Sanity-check independent timeless openability model against the store.
    let ref_openable = ref_openable_revs(&sc);
    assert_eq!(
        openable_revs, ref_openable,
        "seed={seed}: ref_openable mismatch: store={openable_revs:?} ref={ref_openable:?} revs={:?}",
        sc.revs
    );

    let mut open_cache: HashMap<String, String> = HashMap::new();
    let check_scopes = CHECK_SCOPES;
    let check_dates = CHECK_DATES;

    for &scope in &check_scopes {
        for &as_of in &check_dates {
            let line = tl(&mat.store, None, scope, None, None, as_of);
            check_timeline_invariants(&mat, &line, scope, as_of, seed, &mut open_cache);

            // diff(t, t) must always have zero changes.
            let self_diff = df(&mat.store, as_of, as_of, None, scope);
            assert_eq!(
                self_diff.total_changes, 0,
                "seed={seed}: diff({as_of}, {as_of}, scope={scope:?}) non-empty: {self_diff:?}"
            );

            // Reference evaluator cross-check on clean core scenarios: runs
            // purely over raw generated events (zero calls to truth.rs/verbs.rs/eligibility.rs).
            // Assertion-derived authority and semantic same-object coalescing
            // are part of the model, so write-time merge artifacts never skip it.
            if sc.is_core {
                let ref_elig = ref_eligible_revs(&sc, as_of, scope);
                coverage.ref_comparisons_executed.fetch_add(1, Ordering::Relaxed);
                let expected = ref_singleton_winners_at(&sc, &mat.write_fact_ids, &ref_elig, &ref_openable, as_of, scope);
                let actual: BTreeSet<(String, String, String, String, Option<String>)> = line
                    .entries
                    .iter()
                    .filter(|e| {
                        e.slot_cardinality == "single"
                            && e.valid_from.as_str() <= as_of
                            && e.valid_until.as_deref().is_none_or(|u| as_of < u)
                    })
                    .map(|e| (e.scope.clone(), e.object.clone(), e.status.clone(), e.valid_from.clone(), e.valid_until.clone()))
                    .collect();
                assert_eq!(
                    actual, expected,
                    "seed={seed} scope={scope:?} as_of={as_of}: timeline != reference model\nactual={actual:?}\nexpected={expected:?}\nref_elig={ref_elig:?}\nline={line:?}\nsc={sc:?}"
                );
            }
        }

        // Cross-operation diff vs timeline checks.
        let pairs = [("2026-02-01", "2026-04-01"), ("2026-02-01", "2026-07-01"), ("2026-04-01", "2026-07-01")];
        for &(since, until) in &pairs {
            let d = df(&mat.store, since, until, None, scope);
            check_diff_invariants(&mat, &d, since, until, scope, seed, &mut open_cache);

            // Every singleton winner added or transitioned into at `until`
            // must agree with `timeline(until)` on (scope, object, status).
            let tl_until = tl(&mat.store, None, scope, None, None, until);
            let tl_active: HashMap<(String, String, String), (String, String)> = tl_until
                .entries
                .iter()
                .filter(|e| {
                    e.slot_cardinality == "single"
                        && e.valid_from.as_str() <= until
                        && e.valid_until.as_deref().is_none_or(|u| until < u)
                })
                .map(|e| ((e.scope.clone(), e.object.clone(), e.predicate.clone()), (e.status.clone(), e.fact_id.clone())))
                .collect();
            for tr in &d.updated {
                for f in &tr.after {
                    if f.slot_cardinality == "single" && !f.citations.is_empty() {
                        let key = (f.scope.clone(), f.object.clone(), f.predicate.clone());
                        let tl_hit = tl_active.get(&key);
                        assert_eq!(
                            tl_hit.map(|(s, _)| s.as_str()),
                            Some(f.status.as_str()),
                            "seed={seed} diff({since},{until},scope={scope:?}).after != timeline({until}) for {f:?}\ntl_until={tl_until:?}"
                        );
                    }
                }
            }
            for f in &d.added {
                if f.slot_cardinality == "single" && !f.citations.is_empty() {
                    let key = (f.scope.clone(), f.object.clone(), f.predicate.clone());
                    let tl_hit = tl_active.get(&key);
                    assert_eq!(
                        tl_hit.map(|(s, _)| s.as_str()),
                        Some(f.status.as_str()),
                        "seed={seed} diff({since},{until},scope={scope:?}).added != timeline({until}) for {f:?}\ntl_until={tl_until:?}"
                    );
                }
            }
        }

        // Windowed timeline invariants (from, to).
        let win = tl(&mat.store, None, scope, Some("2026-02-01"), Some("2026-05-01"), "2026-07-01");
        check_timeline_invariants(&mat, &win, scope, "2026-07-01", seed, &mut open_cache);
    }

    // Reconfirmation invariant: if our injected reconfirmation is uninterrupted
    // and no conflicting fact exists at the same date, diff across just the
    // reconfirmation window must not invent a phantom transition for it.
    if let Some((base_wi, reconf_wi)) = sc.reconfirmation_pair {
        let base_w = &sc.writes[base_wi];
        let reconf_w = &sc.writes[reconf_wi];
        let uninterrupted = sc.writes.iter().enumerate().all(|(idx, w)| {
            idx == base_wi || idx == reconf_wi || (w.object == base_w.object && w.scope == base_w.scope)
        });
        if uninterrupted {
            let d = df(&mat.store, base_w.valid_from, reconf_w.valid_from, Some(base_w.predicate), base_w.scope);
            assert!(
                d.updated.is_empty(),
                "seed={seed}: uninterrupted reconfirmation caused phantom diff transition: {d:?}"
            );
        }
    }

    // Sampled ingestion-order & SQLite restart invariance.
    if check_order_and_restart {
        // 1. Exact response invariance across SQLite close + reopen.
        let base_db = mat.db_path.clone();
        let mut base_tls = Vec::new();
        let mut base_dfs = Vec::new();
        for &scope in &check_scopes {
            base_tls.push(tl(&mat.store, None, scope, None, None, "2026-07-01"));
            base_dfs.push(df(&mat.store, "2026-02-01", "2026-07-01", None, scope));
        }
        let reopened_same = Store::open(&base_db).unwrap();
        for (i, &scope) in check_scopes.iter().enumerate() {
            let reop_tl = tl(&reopened_same, None, scope, None, None, "2026-07-01");
            assert_eq!(
                base_tls[i], reop_tl,
                "seed={seed} scope={scope:?}: SQLite restart timeline mismatch\nbase={:?}\nreopened={reop_tl:?}",
                base_tls[i]
            );
            let mut base_tl_cache = HashMap::new();
            let base_canon_tl = canonical_timeline_projection(&mat.store, &mat.revoked_revs, &base_tls[i], &mut base_tl_cache, seed);
            let mut reop_tl_cache = HashMap::new();
            let reop_canon_tl = canonical_timeline_projection(&reopened_same, &mat.revoked_revs, &reop_tl, &mut reop_tl_cache, seed);
            assert_eq!(
                base_canon_tl, reop_canon_tl,
                "seed={seed} scope={scope:?}: reopened SQLite DB cannot independently open timeline citations"
            );
            let reop_df = df(&reopened_same, "2026-02-01", "2026-07-01", None, scope);
            assert_eq!(
                base_dfs[i], reop_df,
                "seed={seed} scope={scope:?}: SQLite restart diff mismatch\nbase={:?}\nreopened={reop_df:?}",
                base_dfs[i]
            );
            let mut base_df_cache = HashMap::new();
            let base_canon_df = canonical_diff_projection(&mat.store, &mat.revoked_revs, &base_dfs[i], &mut base_df_cache, seed);
            let mut reop_df_cache = HashMap::new();
            let reop_canon_df = canonical_diff_projection(&reopened_same, &mat.revoked_revs, &reop_df, &mut reop_df_cache, seed);
            assert_eq!(
                base_canon_df, reop_canon_df,
                "seed={seed} scope={scope:?}: reopened SQLite DB cannot independently open diff citations"
            );
            coverage.restart_comparisons.fetch_add(1, Ordering::Relaxed);
        }

        // 2. Semantic projection invariance across permuted write order
        // (preserving relative chronological order within each (scope,
        // predicate, object) lineage, matching write.rs's forward-only merge).
        // `fact_id` itself may differ when an intervening value arrived before
        // vs after a later reconfirmation, so we compare every semantic field.
        let mut rng = Rng::new(seed ^ 0xA5A5_5A5A_1234_5678);
        let mut permuted = default_order.clone();
        rng.shuffle(&mut permuted);
        let mut slots: HashMap<(&str, &str, &str), Vec<usize>> = HashMap::new();
        for &wi in &default_order {
            let w = &sc.writes[wi];
            slots.entry((w.scope, w.predicate, w.object)).or_default().push(wi);
        }
        let mut cursors: HashMap<(&str, &str, &str), usize> = HashMap::new();
        for slot_wi in &mut permuted {
            let w = &sc.writes[*slot_wi];
            let key = (w.scope, w.predicate, w.object);
            let idx = cursors.entry(key).or_insert(0);
            *slot_wi = slots[&key][*idx];
            *idx += 1;
        }
        let mat2 = materialize(&sc, &permuted, true);
        let db_path = mat2.db_path.clone();
        let mat2_write_fact_ids = mat2.write_fact_ids.clone();
        let mat2_revoked_revs = mat2.revoked_revs.clone();
        drop(mat2.store);
        let reopened = Store::open(&db_path).unwrap();

        // Write-order permutations may produce different durable fact_id
        // partitions (documented forward-only `write.rs` behavior). Compare
        // canonical semantic projections instead: every interval/value/status
        // and the complete OPENED revision provenance set, with no raw fact_id
        // or citation-token dependence. Token openings are identical across
        // permutations because revision/passage identity is ingestion-order
        // independent.
        let same_fact_partition = mat.write_fact_ids == mat2_write_fact_ids;
        if !same_fact_partition {
            coverage.semantic_partition_comparisons.fetch_add(1, Ordering::Relaxed);
        }
        if mat.installed_edge_count > 0 {
            coverage.graph_restart_and_order_comparisons.fetch_add(1, Ordering::Relaxed);
        }
        if !sc.retractions.is_empty() {
            coverage.retraction_restart_and_order_comparisons.fetch_add(1, Ordering::Relaxed);
        }
        for (i, &scope) in check_scopes.iter().enumerate() {
            let reop_tl = tl(&reopened, None, scope, None, None, "2026-07-01");
            let mut base_tl_cache = HashMap::new();
            let base_canon_tl = canonical_timeline_projection(&mat.store, &mat.revoked_revs, &base_tls[i], &mut base_tl_cache, seed);
            let mut reop_tl_cache = HashMap::new();
            let reop_canon_tl = canonical_timeline_projection(&reopened, &mat2_revoked_revs, &reop_tl, &mut reop_tl_cache, seed);
            assert_eq!(
                base_canon_tl, reop_canon_tl,
                "seed={seed} scope={scope:?}: canonical ingestion-order timeline mismatch\nbase={:?}\nreopened={reop_tl:?}",
                base_tls[i]
            );
            let reop_df = df(&reopened, "2026-02-01", "2026-07-01", None, scope);
            let mut base_df_cache = HashMap::new();
            let base_canon_df = canonical_diff_projection(&mat.store, &mat.revoked_revs, &base_dfs[i], &mut base_df_cache, seed);
            let mut reop_df_cache = HashMap::new();
            let reop_canon_df = canonical_diff_projection(&reopened, &mat2_revoked_revs, &reop_df, &mut reop_df_cache, seed);
            assert_eq!(
                base_canon_df, reop_canon_df,
                "seed={seed} scope={scope:?}: canonical ingestion-order diff mismatch\nbase={:?}\nreopened={reop_df:?}",
                base_dfs[i]
            );
            coverage.write_order_comparisons.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn run_seed_range(total: u64, sample_every: u64, label: &str) -> CoverageSummary {
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 4).min(total.max(1) as usize);
    let chunk = (total as usize).div_ceil(workers);
    let coverage = Coverage::default();
    std::thread::scope(|s| {
        let mut handles = Vec::new();
        for w in 0..workers {
            let start = (w * chunk) as u64;
            let end = ((w + 1) * chunk).min(total as usize) as u64;
            if start >= end {
                continue;
            }
            let coverage = &coverage;
            handles.push(s.spawn(move || {
                for seed in start..end {
                    // Stratify by scenario family: seed parity selects core
                    // versus graph/retraction scenarios, and every Nth member
                    // of EACH family receives restart + permutation checks.
                    run_seed(seed, (seed / 2) % sample_every == 0, coverage);
                }
            }));
        }
        for h in handles {
            h.join().expect("invariant worker panicked");
        }
    });
    let summary = coverage.summary();
    summary.print_and_assert(label);
    summary
}

#[test]
fn verbs_cross_operation_invariants_ci() {
    let start = Instant::now();
    run_seed_range(500, 10, "ci");
    eprintln!("verbs_cross_operation_invariants_ci: 500 seeds passed in {:.2?}", start.elapsed());
}

#[test]
#[ignore]
fn verbs_cross_operation_invariants_10k_soak() {
    let start = Instant::now();
    run_seed_range(10_000, 20, "10k soak");
    println!(
        "verbs_cross_operation_invariants_10k_soak: 10000 seeds passed in {:.2?}",
        start.elapsed()
    );
}

#[test]
#[ignore]
fn verbs_cross_operation_invariants_single_seed_debug() {
    let seed: u64 = std::env::var("MEM_INVARIANT_SEED").unwrap().parse().unwrap();
    let coverage = Coverage::default();
    run_seed(seed, true, &coverage);
}
