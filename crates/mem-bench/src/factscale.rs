//! Fact-scale benchmark (`mem-bench fact-scale`): isolates SQLite, lock-hold
//! and truth-maintenance scaling across twelve workload families with zero
//! model-provider calls. Neural inference is disabled for deterministic
//! graph/SQL measurement (the report records that explicitly); every workload
//! drives the same two-phase snapshot/finalize discipline the HTTP handlers
//! use, so lock-hold time is measured exactly where the server releases
//! `Mutex<Store>`.
//!
//! Correctness is enforced, not implied: every workload family contributes
//! oracle checks to a `CorrectnessTracker`, the report carries a structured
//! verdict, and the process exit code is 0 PASS / 1 FAIL / 2 usage /
//! 3 INCOMPLETE — a silent green run is impossible by construction.

use mem_core::facts::{self, FactSupportInput, FactWriteSpec};
use mem_core::facts::edges::FactEdgeSpec;
use mem_core::store::Store;
use mem_core::types::ManifestEntry;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Percentile of a sorted slice with nearest-rank indexing — the conventional
/// p50/p95/p99 summary statistic for benchmark iterations.
pub(crate) fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    // Canonical nearest-rank: the p-th percentile is the value at rank
    // ceil(p/100 * n), one-based — p50 of 1..=100 is 50, never interpolated.
    let rank = (p / 100.0 * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted[rank.min(sorted.len()) - 1]
}

fn summarize(mut latencies: Vec<f64>, mut lock_holds: Vec<f64>) -> (f64, f64, f64, f64, f64) {
    latencies.sort_by(|a, b| a.partial_cmp(b).unwrap());
    lock_holds.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (
        percentile(&latencies, 50.0),
        percentile(&latencies, 95.0),
        percentile(&latencies, 99.0),
        percentile(&lock_holds, 50.0),
        percentile(&lock_holds, 95.0),
    )
}

fn rss_kb() -> u64 {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn db_bytes(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn entry(revision: &str, project: &str, occurred_at: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: revision.into(), title: revision.into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "bench".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "bench".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some(occurred_at.into()),
        author: "bench".into(), source_type: "synthetic".into(), project: project.into(),
        scope: String::new(), authority: 0, supersedes: None, supersede_mode: String::new(),
        claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn sha256_span_prefix(bytes: &[u8]) -> String {
    mem_core::facts::sha256_span_prefix(bytes)
}

/// Shared benchmark store: one SQLite file inside a temp directory, accessed
/// through the same `Arc<Mutex<Store>>` discipline the server uses.
struct World {
    _dir: tempfile::TempDir,
    db: std::path::PathBuf,
    store: Arc<Mutex<Store>>,
}

impl World {
    fn open() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("facts.db");
        let store = Arc::new(Mutex::new(Store::open(&db).unwrap()));
        World { _dir: dir, db, store }
    }

    /// Import one grounding revision whose text is the concatenation of the
    /// given sentences.
    fn import(&self, revision: &str, sentences: &[String], occurred: &str) {
        let text = sentences.join(" ");
        let mut e = entry(revision, "alpha", occurred);
        e.sha256 = mem_core::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        let mut guard = self.store.lock().unwrap();
        guard.import_snapshot(&e, text.as_bytes()).expect("import");
    }

    /// Build a support input for the passage containing `needle`, robust to
    /// however segmentation split the revision text.
    fn support(&self, revision: &str, needle: &str) -> FactSupportInput {
        let guard = self.store.lock().unwrap();
        let (pid, ptext) = mem_core::store::test_passage_containing(&guard, revision, needle)
            .expect("passage containing needle");
        let start = ptext.find(needle).expect("needle in passage");
        let end = start + needle.len();
        FactSupportInput {
            passage_id: pid,
            span_start: start,
            span_end: end,
            span_digest: sha256_span_prefix(&ptext.as_bytes()[start..end]),
        }
    }

    /// Write one fact and classify the receipt: committed fresh content
    /// versus an idempotent replay of an already-present key.
    fn write_classified(&self, spec: &FactWriteSpec) -> (String, bool) {
        let mut guard = self.store.lock().unwrap();
        let receipt = facts::upsert_fact(&mut guard, spec).expect("fact write");
        let replayed = receipt.status == "already_present";
        (receipt.fact_id, replayed)
    }

    fn write(&self, spec: &FactWriteSpec) -> String {
        self.write_classified(spec).0
    }

    fn write_edge(&self, from: &str, to: &str, edge_type: &str) {
        let mut guard = self.store.lock().unwrap();
        facts::edges::upsert_fact_edge(&mut guard, &FactEdgeSpec {
            project: "alpha".into(),
            from_fact_id: from.into(),
            to_fact_id: to.into(),
            edge_type: edge_type.into(),
            revision: String::new(),
        }).expect("edge write");
    }
}

#[allow(clippy::too_many_arguments)]
fn fact_spec(
    key: &str, subject: &str, predicate: &str, object: &str,
    cardinality: &str, semantics: &str, valid_from: &str,
    supports: Vec<FactSupportInput>,
) -> FactWriteSpec {
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: subject.into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: predicate.into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: cardinality.into(),
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "factscale".into(),
        tags: Vec::new(), fact_semantics: semantics.into(), supports,
        support_groups: vec![],
    }
}

/// Unified read-timing boundary (A10): one consistent measurement shape for
/// cold, warm and concurrent reads. `total_ms` spans lock acquisition through
/// the end of off-lock finalization — post-hoc JSON serialization is never
/// inside any latency number, and cold/warm comparisons use identical
/// `include_metrics` settings by construction of the callers.
#[derive(Debug, Clone, Copy)]
struct ReadTiming {
    lock_wait_ms: f64,
    lock_hold_ms: f64,
    finalize_ms: f64,
    total_ms: f64,
}

/// One metered search read exactly as the server performs it: SQL inputs
/// under the mutex guard, truth resolution and ranking off it.
fn timed_search(store: &Arc<Mutex<Store>>, query: &str, as_of: &str) -> (ReadTiming, facts::FactSearchResponse) {
    let t0 = Instant::now();
    let t_wait = Instant::now();
    let guard = store.lock().unwrap();
    let wait = t_wait.elapsed().as_secs_f64() * 1000.0;
    let t_hold = Instant::now();
    let snapshot = facts::fact_search_snapshot(&guard, &["alpha".to_string()], query, as_of, "", false).expect("snapshot");
    drop(guard);
    let hold = t_hold.elapsed().as_secs_f64() * 1000.0;
    let t_fin = Instant::now();
    let response = snapshot.rank(10).expect("rank");
    let finalize = t_fin.elapsed().as_secs_f64() * 1000.0;
    let total = t0.elapsed().as_secs_f64() * 1000.0;
    (ReadTiming { lock_wait_ms: wait, lock_hold_ms: hold, finalize_ms: finalize, total_ms: total }, response)
}

/// One metered explain read under the identical boundary. `include_metrics`
/// is an explicit parameter so cold and warm comparisons ALWAYS agree on it.
fn timed_explain(store: &Arc<Mutex<Store>>, fact_id: &str, as_of: &str, include_metrics: bool) -> (ReadTiming, facts::explain::ExplainResponse) {
    let req = facts::explain::ExplainRequest {
        fact_id: Some(fact_id.to_string()),
        subject: None, predicate: None, query: None,
        as_of: Some(as_of.to_string()), scope: None,
        include_metrics,
    };
    let t0 = Instant::now();
    let t_wait = Instant::now();
    let guard = store.lock().unwrap();
    let wait = t_wait.elapsed().as_secs_f64() * 1000.0;
    let t_hold = Instant::now();
    let snapshot = facts::explain::explain_snapshot(&guard, &["alpha".to_string()], &req).expect("explain snapshot");
    drop(guard);
    let hold = t_hold.elapsed().as_secs_f64() * 1000.0;
    let t_fin = Instant::now();
    let response = snapshot.finalize_response().expect("explain finalize");
    let finalize = t_fin.elapsed().as_secs_f64() * 1000.0;
    let total = t0.elapsed().as_secs_f64() * 1000.0;
    (ReadTiming { lock_wait_ms: wait, lock_hold_ms: hold, finalize_ms: finalize, total_ms: total }, response)
}

/// Measured iteration series: totals/holds per measured iteration plus the
/// last response for correctness inspection. The first iteration of each
/// series is the warm-up and is discarded from the statistics — but its
/// response is still available to oracles when it is the ONLY iteration.
/// `invalid_samples` counts measured responses the per-iteration validator
/// rejected: validation runs on EVERY measured response inside the series
/// loop (outside the timed section), so an intermittent invalid response
/// fails certification even when the final iteration happens to be valid.
struct Series<T> {
    totals: Vec<f64>,
    holds: Vec<f64>,
    finalizes: Vec<f64>,
    invalid_samples: usize,
    last: T,
}

fn measure_search(store: &Arc<Mutex<Store>>, query: &str, as_of: &str, iters: usize, validate: impl Fn(&facts::FactSearchResponse) -> bool) -> Series<facts::FactSearchResponse> {
    let mut totals = Vec::with_capacity(iters);
    let mut holds = Vec::with_capacity(iters);
    let mut finalizes = Vec::with_capacity(iters);
    let mut invalid_samples = 0usize;
    let mut last = None;
    for i in 0..iters + 1 {
        let (t, response) = timed_search(store, query, as_of);
        if i > 0 {
            totals.push(t.total_ms);
            holds.push(t.lock_hold_ms);
            finalizes.push(t.finalize_ms);
            if !validate(&response) {
                invalid_samples += 1;
            }
        }
        last = Some(response);
    }
    Series { totals, holds, finalizes, invalid_samples, last: last.expect("at least one iteration") }
}

fn measure_explain(store: &Arc<Mutex<Store>>, fact_id: &str, as_of: &str, iters: usize, validate: impl Fn(&facts::explain::ExplainResponse) -> bool) -> Series<facts::explain::ExplainResponse> {
    let mut totals = Vec::with_capacity(iters);
    let mut holds = Vec::with_capacity(iters);
    let mut finalizes = Vec::with_capacity(iters);
    let mut invalid_samples = 0usize;
    let mut last = None;
    for i in 0..iters + 1 {
        let (t, response) = timed_explain(store, fact_id, as_of, true);
        if i > 0 {
            totals.push(t.total_ms);
            holds.push(t.lock_hold_ms);
            finalizes.push(t.finalize_ms);
            if !validate(&response) {
                invalid_samples += 1;
            }
        }
        last = Some(response);
    }
    Series { totals, holds, finalizes, invalid_samples, last: last.expect("at least one iteration") }
}

/// Enforced correctness oracle surface (A9): every workload family registers
/// checks against REAL outcomes; any failure makes the run FAIL with exit 1.
struct CorrectnessTracker {
    total: usize,
    passed: usize,
    failures: Vec<String>,
}

impl CorrectnessTracker {
    fn new() -> Self {
        CorrectnessTracker { total: 0, passed: 0, failures: Vec::new() }
    }

    /// Register one oracle check. `label` names the workload family and
    /// expectation; `detail` carries the observed values for the report.
    fn check(&mut self, label: &str, ok: bool, detail: impl Into<String>) {
        self.total += 1;
        if ok {
            self.passed += 1;
        } else {
            self.failures.push(format!("{label}: {}", detail.into()));
        }
    }
}

struct WorkloadOut {
    name: &'static str,
    size: u64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    lock_hold_p50_ms: f64,
    lock_hold_p95_ms: f64,
    finalize_p50_ms: f64,
    db_bytes: u64,
    rss_kb: u64,
    /// Honest scaling ratios versus the previous measured size in this
    /// workload family: the size multiplier (2.5 for a 4,000 -> 10,000
    /// ladder step, never silently labeled a "doubling") and the observed
    /// p50 latency multiplier across that step.
    size_ratio_vs_previous: Option<f64>,
    latency_ratio_vs_previous: Option<f64>,
    /// Number of measured (post-warmup) samples behind the percentiles —
    /// zero makes the run INCOMPLETE, never silently green.
    measured_samples: usize,
    note: String,
    /// Structured per-workload extras: mixed-ratio write/read counts,
    /// concurrency integrity counters, the restart parity object.
    extra: Option<Value>,
}

/// Push one measured workload row, computing honest size/latency ratios
/// against the previous rung of the same family. Returns the new previous
/// (size, p50) pair for the next rung.
#[allow(clippy::too_many_arguments)]
fn push_out<T>(out: &mut Vec<WorkloadOut>, name: &'static str, size: u64, series: Series<T>, world: &World, prev: Option<(u64, f64)>, note: String) -> Option<(u64, f64)> {
    let measured = series.totals.len();
    let finalize_p50 = percentile(&{
        let mut f = series.finalizes.clone();
        f.sort_by(|a, b| a.partial_cmp(b).unwrap());
        f
    }, 50.0);
    let (p50, p95, p99, lh50, lh95) = summarize(series.totals, series.holds);
    let (size_ratio, latency_ratio) = match prev {
        Some((prev_size, prev_p50)) if prev_size > 0 => (
            Some(size as f64 / prev_size as f64),
            Some(if prev_p50 > 0.0 { p50 / prev_p50 } else { 0.0 }),
        ),
        _ => (None, None),
    };
    out.push(WorkloadOut {
        name, size, p50_ms: p50, p95_ms: p95, p99_ms: p99,
        lock_hold_p50_ms: lh50, lock_hold_p95_ms: lh95,
        finalize_p50_ms: finalize_p50,
        db_bytes: db_bytes(&world.db), rss_kb: rss_kb(),
        size_ratio_vs_previous: size_ratio, latency_ratio_vs_previous: latency_ratio,
        measured_samples: measured, note,
        extra: None,
    });
    Some((size, p50))
}

const AS_OF: &str = "2026-06-01";

/// Family 1: independent singleton slots at incremental sizes — full
/// fact_search_snapshot + truth resolution + ranking per read.
fn workload_independent_singletons(sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let sentences: Vec<String> = (0..max_size)
        .map(|i| format!("Entity{i} prefers beverage number {i} for breakfast."))
        .collect();
    world.import("rev-singletons", &sentences, "2025-01-01");
    let mut built = 0usize;
    let mut prev: Option<(u64, f64)> = None;
    for &size in sizes {
        while built < size {
            let sentence = format!("Entity{built} prefers beverage number {built}");
            let support = world.support("rev-singletons", &sentence);
            let spec = fact_spec(
                &format!("sig-{built}"), &format!("Entity{built}"), "prefers_beverage",
                &format!("beverage number {built}"), "single", "", "2025-01-02",
                vec![support],
            );
            world.write(&spec);
            built += 1;
        }
        // Per-iteration oracle: EVERY measured read must surface grounded
        // singletons — an intermittent empty regression cannot hide behind
        // the final iteration.
        let series = measure_search(&world.store, "beverage", AS_OF, iters,
            |r| r.status == "ok" && !r.facts.is_empty());
        tracker.check(
            "independent_singletons_search grounded result present",
            series.last.status == "ok" && !series.last.facts.is_empty(),
            format!("size={size} status={} facts={}", series.last.status, series.last.facts.len()),
        );
        tracker.check(
            "independent_singletons_search every measured read valid",
            series.invalid_samples == 0,
            format!("size={size} invalid_samples={}", series.invalid_samples),
        );
        prev = push_out(out, "independent_singletons_search", size as u64, series, &world, prev, String::new());
    }
}

/// Families 2 and 3: multi-cardinality memberships and dated episodes
/// accumulating on shared slots — resolution must stay linear in rows.
fn workload_multi_rows(kind: &'static str, semantics: &str, sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let predicate = if semantics == "membership" { "attends_club" } else { "ate_at" };
    let sentences: Vec<String> = (0..max_size)
        .map(|i| format!("Alice {predicate} item{i} on occasion {i}."))
        .collect();
    world.import(&format!("rev-{kind}"), &sentences, "2025-01-01");
    let mut built = 0usize;
    let mut prev: Option<(u64, f64)> = None;
    for &size in sizes {
        while built < size {
            let sentence = format!("Alice {predicate} item{built} on occasion {built}");
            let support = world.support(&format!("rev-{kind}"), &sentence);
            let valid_from = if semantics == "episode" {
                format!("2025-{:02}-{:02}", (built % 12) + 1, (built % 28) + 1)
            } else {
                "2025-01-02".to_string()
            };
            let spec = fact_spec(
                &format!("{kind}-{built}"), "Alice", predicate, &format!("item{built}"),
                "multi", semantics, &valid_from, vec![support],
            );
            world.write(&spec);
            built += 1;
        }
        let series = measure_search(&world.store, predicate, AS_OF, iters,
            |r| r.status == "ok" && !r.facts.is_empty());
        tracker.check(
            "multi-row search grounded result present",
            series.last.status == "ok" && !series.last.facts.is_empty(),
            format!("{kind} size={size} status={} facts={}", series.last.status, series.last.facts.len()),
        );
        tracker.check(
            "multi-row search every measured read valid",
            series.invalid_samples == 0,
            format!("{kind} size={size} invalid_samples={}", series.invalid_samples),
        );
        let name: &'static str = if semantics == "membership" { "memberships_multi_search" } else { "episodes_dated_search" };
        prev = push_out(out, name, size as u64, series, &world, prev, String::new());
    }
}

/// Family 4: deep single-fact assertion history — assertion projection
/// scaling measured through targeted explain of the one accumulated fact.
fn workload_deep_assertions(sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let sentences: Vec<String> = (0..max_size.max(1))
        .map(|i| format!("Alice lives in Lisbon since measurement {i}."))
        .collect();
    world.import("rev-deep", &sentences, "2025-01-01");
    let mut fact_id = String::new();
    let mut built = 0usize;
    let mut prev: Option<(u64, f64)> = None;
    for &size in sizes {
        while built < size {
            let sentence = format!("Alice lives in Lisbon since measurement {built}");
            let support = world.support("rev-deep", &sentence);
            let spec = fact_spec(
                // Distinct idempotency keys with distinct valid windows and
                // independent support assertions accumulate assertion history
                // on the one logical slot/fact.
                &format!("deep-{built}"), "Alice", "lives_in", "Lisbon",
                "single", "", "2025-01-02", vec![support],
            );
            fact_id = world.write(&spec);
            built += 1;
        }
        // Exact merge-contract oracle on EVERY measured response: N merged
        // reconfirmations produce exactly N assertions, each with exactly
        // one single-span support group — never merely "non-empty".
        let series = measure_explain(&world.store, &fact_id, AS_OF, iters,
            |r| r.status == "ok" && r.assertions.len() == size && r.support_groups.len() == size);
        tracker.check(
            "deep_assertion_explain exact assertion and group counts",
            series.last.status == "ok" && series.last.assertions.len() == size && series.last.support_groups.len() == size,
            format!("size={size} status={} assertions={} support_groups={} expected={size}/{size}",
                series.last.status, series.last.assertions.len(), series.last.support_groups.len()),
        );
        tracker.check(
            "deep_assertion_explain every measured read exact",
            series.invalid_samples == 0,
            format!("size={size} invalid_samples={}", series.invalid_samples),
        );
        prev = push_out(out, "deep_assertion_explain", size as u64, series, &world, prev,
            "assertion projection over accumulated single-fact history".to_string());
    }
}

/// Families 5-8 share one graph construction helper: write `n` singleton
/// facts, return their ids in order.
fn write_graph_facts(world: &World, revision: &str, n: usize, key_prefix: &str) -> Vec<String> {
    let sentences: Vec<String> = (0..n)
        .map(|i| format!("Node{i} carries value number {i}."))
        .collect();
    world.import(revision, &sentences, "2025-01-01");
    let mut ids = Vec::with_capacity(n);
    for i in 0..n {
        let sentence = format!("Node{i} carries value number {i}");
        let support = world.support(revision, &sentence);
        let spec = fact_spec(
            &format!("{key_prefix}-{i}"), &format!("Node{i}"), "carries_value",
            &format!("value number {i}"), "single", "", "2025-01-02", vec![support],
        );
        ids.push(world.write(&spec));
    }
    ids
}

/// Build the 1-root + 300-leaf hub world: deterministic content, so repeated
/// construction yields identical ids for cold-cache measurement worlds.
fn build_hub_world() -> (World, String, String) {
    let world = World::open();
    let ids = write_graph_facts(&world, "rev-hub", 301, "hub");
    let root = ids[0].clone();
    for leaf in &ids[1..] {
        world.write_edge(leaf, &root, "depends_on");
    }
    (world, root, ids[150].clone())
}

/// Family 5: wide 1-to-many dependency hub — BOTH the root (300 incident
/// edges) and one leaf (1 incident edge), cold and warm. The caller-owned
/// diagnostic fast-path is verified as hard correctness oracles through the
/// metrics surface on every measured response.
fn workload_wide_hub(iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    // Warm measurements: one construction serves both endpoints.
    let (world, root, leaf) = build_hub_world();

    // Per-iteration hub oracles: EVERY measured root explain must examine
    // exactly 300 diagnostic edges, preload zero rows, and surface all 300
    // incident edges — never just the final sample.
    let root_series = measure_explain(&world.store, &root, AS_OF, iters,
        |r| r.status == "ok" && r.edges.len() == 300
            && r.resolution_metrics.as_ref().is_some_and(|m| m.diagnostic_edges_examined == 300 && m.diagnostic_rows_preloaded == 0));
    let metrics = root_series.last.resolution_metrics.as_ref();
    let (edges_examined, rows_loaded) = metrics
        .map(|m| (m.diagnostic_edges_examined, m.diagnostic_rows_preloaded))
        .unwrap_or((usize::MAX, usize::MAX));
    tracker.check(
        "wide_hub root diagnostic edges examined",
        edges_examined == 300,
        format!("diagnostic_edges_examined={edges_examined} expected=300"),
    );
    tracker.check(
        "wide_hub root fast-path rows loaded",
        rows_loaded == 0,
        format!("diagnostic_rows_preloaded={rows_loaded} expected=0"),
    );
    tracker.check(
        "wide_hub root incident edge surface",
        root_series.last.edges.len() == 300,
        format!("response.edges.len()={} expected=300", root_series.last.edges.len()),
    );
    tracker.check(
        "wide_hub root every measured read exact",
        root_series.invalid_samples == 0,
        format!("invalid_samples={}", root_series.invalid_samples),
    );
    push_out(out, "wide_hub_300_root_explain_warm", 300, root_series, &world, None,
        format!("root explain; diagnostic_edges_examined={edges_examined} diagnostic_rows_preloaded={rows_loaded}"));

    let leaf_series = measure_explain(&world.store, &leaf, AS_OF, iters,
        |r| r.status == "ok" && r.edges.len() == 1
            && r.resolution_metrics.as_ref().is_some_and(|m| m.diagnostic_rows_preloaded == 0));
    let leaf_rows_loaded = leaf_series.last.resolution_metrics.as_ref().map(|m| m.diagnostic_rows_preloaded).unwrap_or(usize::MAX);
    tracker.check(
        "wide_hub leaf fast-path rows loaded",
        leaf_rows_loaded == 0,
        format!("diagnostic_rows_preloaded={leaf_rows_loaded} expected=0"),
    );
    push_out(out, "wide_hub_300_leaf_explain_warm", 300, leaf_series, &world, None,
        format!("leaf explain (1 incident edge); diagnostic_rows_preloaded={leaf_rows_loaded}"));
    drop(world);

    // Cold measurements: freshly constructed worlds — the very first explain
    // pays full graph materialization. One single-sample row per endpoint.
    for (endpoint, row_name) in [("root", "wide_hub_300_root_explain_cold"), ("leaf", "wide_hub_300_leaf_explain_cold")] {
        let (world, root, leaf) = build_hub_world();
        let target = if endpoint == "root" { &root } else { &leaf };
        let (t, response) = timed_explain(&world.store, target, AS_OF, true);
        let rows_loaded = response.resolution_metrics.as_ref().map(|m| m.diagnostic_rows_preloaded).unwrap_or(usize::MAX);
        let edges_examined = response.resolution_metrics.as_ref().map(|m| m.diagnostic_edges_examined).unwrap_or(usize::MAX);
        if endpoint == "root" {
            tracker.check(
                "wide_hub root cold fast-path",
                rows_loaded == 0 && edges_examined == 300 && response.edges.len() == 300,
                format!("rows_loaded={rows_loaded} edges_examined={edges_examined} edges={}", response.edges.len()),
            );
        }
        out.push(WorkloadOut {
            name: row_name, size: 300,
            p50_ms: t.total_ms, p95_ms: t.total_ms, p99_ms: t.total_ms,
            lock_hold_p50_ms: t.lock_hold_ms, lock_hold_p95_ms: t.lock_hold_ms,
            finalize_p50_ms: t.finalize_ms,
            db_bytes: db_bytes(&world.db), rss_kb: rss_kb(),
            size_ratio_vs_previous: None, latency_ratio_vs_previous: None, measured_samples: 1,
            note: format!("single cold {endpoint} read after fresh construction; diagnostic_rows_preloaded={rows_loaded}"),
            extra: None,
        });
    }
}

/// Family 6: deep dependency chains at exact boundary depths 7, 8, 9 — the
/// depth budget (MAX_EDGE_DEPTH = 8) must degrade the over-depth chain to
/// needs_recheck with the per-fact needs_recheck_depth reason, while in-depth
/// chains stay active.
fn workload_deep_chains(iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    for depth in [7usize, 8, 9] {
        let world = World::open();
        let ids = write_graph_facts(&world, &format!("rev-chain-{depth}"), depth + 1, &format!("chain{depth}"));
        for i in 0..depth {
            world.write_edge(&ids[i], &ids[i + 1], "depends_on");
        }
        let (expect_belief, expect_reason) = if depth <= 8 { ("active", "active") } else { ("needs_recheck", "needs_recheck_depth") };
        let series = measure_explain(&world.store, &ids[0], AS_OF, iters,
            |r| r.belief_status.as_deref() == Some(expect_belief)
                && r.resolution.as_ref().is_some_and(|res| res.reason == expect_reason));
        let reason = series.last.resolution.as_ref().map(|r| r.reason.clone()).unwrap_or_else(|| "<none>".to_string());
        let belief = series.last.belief_status.clone().unwrap_or_else(|| "<none>".to_string());
        tracker.check(
            "deep_chain depth boundary status",
            belief == expect_belief && reason == expect_reason,
            format!("depth={depth} belief_status={belief} reason={reason} expected={expect_belief}/{expect_reason}"),
        );
        tracker.check(
            "deep_chain every measured read exact",
            series.invalid_samples == 0,
            format!("depth={depth} invalid_samples={}", series.invalid_samples),
        );
        push_out(out, "deep_chain_explain", depth as u64, series, &world, None,
            format!("depends_on chain depth {depth}; belief={belief} reason={reason}"));
    }
}

/// Family 7: dense overlapping diamonds — multi-path DAG deduplication and
/// SCC stability under repeated corrective overlays.
fn workload_diamonds(iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    let world = World::open();
    let width = 8usize;
    let layers = 4usize;
    let n = width * layers + 2;
    let ids = write_graph_facts(&world, "rev-diamond", n, "dia");
    let root = ids[0].clone();
    let sink = ids[n - 1].clone();
    // Root depends on every first-layer node; each layer depends on every
    // node of the next; the last layer depends on the sink — overlapping
    // multi-path diamonds throughout.
    for w in 0..width {
        world.write_edge(&root, &ids[1 + w], "depends_on");
    }
    for layer in 0..layers - 1 {
        for a in 0..width {
            for b in 0..width {
                let from = &ids[1 + layer * width + a];
                let to = &ids[1 + (layer + 1) * width + b];
                world.write_edge(from, to, "depends_on");
            }
        }
    }
    for w in 0..width {
        world.write_edge(&ids[1 + (layers - 1) * width + w], &sink, "depends_on");
    }
    let series = measure_explain(&world.store, &root, AS_OF, iters,
        |r| r.status == "ok" && r.belief_status.is_some());
    tracker.check(
        "dense_diamonds resolution completes",
        series.last.status == "ok" && series.last.belief_status.is_some() && series.invalid_samples == 0,
        format!("status={} belief={:?} invalid_samples={}", series.last.status, series.last.belief_status, series.invalid_samples),
    );
    push_out(out, "dense_diamonds_explain", n as u64, series, &world, None,
        format!("{width}x{layers} overlapping diamonds"));
}

/// Family 8: cyclic components — closed corrects rings of sizes 2, 8, 12, 50.
/// Mutual-correction rings must surface as conflicted with the edge-origin
/// conflict reason, never as a hang or a silently active ring.
fn workload_cycles(iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    for ring in [2usize, 8, 12, 50] {
        let world = World::open();
        let ids = write_graph_facts(&world, &format!("rev-ring-{ring}"), ring, &format!("ring{ring}"));
        for i in 0..ring {
            world.write_edge(&ids[i], &ids[(i + 1) % ring], "corrects");
        }
        let series = measure_explain(&world.store, &ids[0], AS_OF, iters,
            |r| r.belief_status.as_deref() == Some("conflicted")
                && r.resolution.as_ref().is_some_and(|res| res.reason == "conflicted_edge"));
        let reason = series.last.resolution.as_ref().map(|r| r.reason.clone()).unwrap_or_else(|| "<none>".to_string());
        let belief = series.last.belief_status.clone().unwrap_or_else(|| "<none>".to_string());
        tracker.check(
            "cyclic_component corrects ring conflicts",
            belief == "conflicted" && reason == "conflicted_edge" && series.invalid_samples == 0,
            format!("ring={ring} belief_status={belief} reason={reason} invalid_samples={} expected=conflicted/conflicted_edge", series.invalid_samples),
        );
        push_out(out, "cyclic_component_explain", ring as u64, series, &world, None,
            format!("closed corrects ring size {ring}; belief={belief}"));
    }
}

/// Family 9: partial revision withdrawal — revoke the grounding of a share
/// of facts, then verify BOTH an unaffected control fact (stays active) AND
/// a revoked target (unsupported_or_revoked, never active), plus warm repeat
/// projected-vector/readout stability: repeat explains must produce
/// byte-identical resolution output.
fn workload_partial_withdrawal(iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    let world = World::open();
    let n = 200usize;
    // Each fact grounded in its OWN revision so withdrawal is selective.
    let mut ids = Vec::with_capacity(n);
    for i in 0..n {
        let revision = format!("rev-wd-{i}");
        let sentence = format!("Holder{i} owns ticket number {i}.");
        world.import(&revision, std::slice::from_ref(&sentence), "2025-01-01");
        let support = world.support(&revision, &sentence);
        let spec = fact_spec(
            &format!("wd-{i}"), &format!("Holder{i}"), "owns_ticket",
            &format!("ticket number {i}"), "single", "", "2025-01-02", vec![support],
        );
        ids.push(world.write(&spec));
    }
    // Withdraw a third of the grounding revisions.
    {
        let guard = world.store.lock().unwrap();
        for i in 0..n {
            if i % 3 == 0 {
                mem_core::store::revoke(&guard, &format!("rev-wd-{i}"), "alpha").expect("revoke");
            }
        }
    }
    // Control: an unaffected fact (index 1 is not a multiple of 3).
    let control = ids[1].clone();
    // Revoked target: index 0 IS a multiple of 3 — its only grounding is gone.
    let revoked = ids[0].clone();
    let series = measure_explain(&world.store, &control, AS_OF, iters,
        |r| r.status == "ok" && r.belief_status.as_deref() == Some("active")
            && r.resolution.as_ref().is_some_and(|res| res.evidence == "grounded" && res.reason == "active"));
    let control_resolution = series.last.resolution.as_ref();
    let control_evidence = control_resolution.map(|r| r.evidence.as_str()).unwrap_or("<none>");
    let control_belief = series.last.belief_status.as_deref().unwrap_or("<none>");
    tracker.check(
        "partial_withdrawal control stays active",
        control_belief == "active" && control_evidence == "grounded",
        format!("control belief={control_belief} evidence={control_evidence} expected=active/grounded"),
    );
    tracker.check(
        "partial_withdrawal every measured control read valid",
        series.invalid_samples == 0,
        format!("invalid_samples={}", series.invalid_samples),
    );
    let (_, revoked_response) = timed_explain(&world.store, &revoked, AS_OF, true);
    let revoked_evidence = revoked_response.resolution.as_ref().map(|r| r.evidence.as_str()).unwrap_or("<none>");
    let revoked_belief = revoked_response.belief_status.as_deref().unwrap_or("<none>");
    tracker.check(
        "partial_withdrawal revoked target unsupported",
        revoked_belief != "active" && revoked_evidence == "unsupported_or_revoked",
        format!("revoked belief={revoked_belief} evidence={revoked_evidence} expected=non-active/unsupported_or_revoked"),
    );
    // Stability oracle: two further explains must serialize identically.
    let first = serde_json::to_value(&series.last).unwrap_or(json!(null));
    let second_series = measure_explain(&world.store, &control, AS_OF, 1,
        |r| r.status == "ok" && r.belief_status.as_deref() == Some("active"));
    let second = serde_json::to_value(&second_series.last).unwrap_or(json!(null));
    let stable = first["resolution"] == second["resolution"] && first["belief_status"] == second["belief_status"];
    tracker.check(
        "partial_withdrawal warm repeat stable",
        stable,
        format!("repeat resolution/belief stability={stable}"),
    );
    push_out(out, "partial_withdrawal_explain", n as u64, series, &world, None,
        format!("1/3 revisions revoked; warm repeat stable={stable}"));
}

/// Family 10: targeted explain at scale — cold vs warm, plus honest mixed
/// read/write ratios measuring cold-cache rebuild cost under write pressure.
/// Mixed ratios execute REAL complete workload cycles: every measured read in
/// the write-bearing ratios is preceded by a fresh committed mutation, with
/// workload-prefixed idempotency keys never reused across ratios.
fn workload_explain_at_scale(sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let sentences: Vec<String> = (0..max_size)
        .map(|i| format!("Agent{i} uses toolchain number {i} daily."))
        .collect();
    world.import("rev-scale10k", &sentences, "2025-01-01");
    // B3: the mixed-ratio writes ground in a DEDICATED support revision
    // whose content is independent of --sizes — mixed cycles must never
    // index into the scale corpus, so `--sizes 1 --iters 7` and
    // `--sizes 10 --iters 11` run cleanly instead of panicking on a missing
    // Agent{cycle} sentence.
    world.import("rev-mixed-support", &["Mixed workload cycle support evidence sentence.".to_string()], "2025-01-01");
    let mut ids = Vec::with_capacity(max_size);
    for i in 0..max_size {
        let sentence = format!("Agent{i} uses toolchain number {i}");
        let support = world.support("rev-scale10k", &sentence);
        let spec = fact_spec(
            &format!("s10k-{i}"), &format!("Agent{i}"), "uses_toolchain",
            &format!("toolchain number {i}"), "single", "", "2025-01-02", vec![support],
        );
        ids.push(world.write(&spec));
    }
    // Connect a modest component so explain exercises the edge closure.
    let edge_n = ids.len().min(40);
    for w in ids[..edge_n].windows(2) {
        world.write_edge(&w[0], &w[1], "depends_on");
    }
    // Read target: the chain END. Any mid-chain target sits more depends_on
    // hops above the end than the depth budget allows (ids[20] is 19 hops
    // deep in a 40-edge chain), so it honestly resolves needs_recheck_depth
    // — never active. The strict per-iteration oracle requires a target
    // whose truthful answer IS active/grounded; the closure still spans the
    // full component either way, so resolution cost is unchanged.
    let target = ids[edge_n - 1].clone();

    // Cold read: the very first explain over a never-resolved cache pays the
    // full graph materialization at scale. Cold and warm rows both use
    // include_metrics=true — the unified boundary makes them comparable.
    let (cold_t, cold_response) = timed_explain(&world.store, &target, AS_OF, true);
    out.push(WorkloadOut {
        name: "explain_scale_cold", size: max_size as u64,
        p50_ms: cold_t.total_ms, p95_ms: cold_t.total_ms, p99_ms: cold_t.total_ms,
        lock_hold_p50_ms: cold_t.lock_hold_ms, lock_hold_p95_ms: cold_t.lock_hold_ms,
        finalize_p50_ms: cold_t.finalize_ms,
        db_bytes: db_bytes(&world.db), rss_kb: rss_kb(),
        size_ratio_vs_previous: None, latency_ratio_vs_previous: None, measured_samples: 1,
        note: "first read after construction; cold-cache truth resolution".to_string(),
        extra: None,
    });

    // Warm reads: repeated explains over a warm cache, every one validated.
    let warm = measure_explain(&world.store, &target, AS_OF, iters,
        |r| r.status == "ok" && r.belief_status.as_deref() == Some("active"));
    tracker.check(
        "explain_at_scale warm read resolves",
        warm.last.status == "ok" && warm.invalid_samples == 0,
        format!("status={} invalid_samples={}", warm.last.status, warm.invalid_samples),
    );
    // Cold/warm semantic parity: identical target, identical pipeline — the
    // cold response must equal the warm response exactly once
    // resolution_metrics (wall-clock payloads) are stripped. A divergence
    // means cache state leaks into resolution semantics.
    let cold_json = {
        let mut v = serde_json::to_value(&cold_response).unwrap_or(json!(null));
        v["resolution_metrics"] = json!(null);
        v
    };
    let warm_json = {
        let mut v = serde_json::to_value(&warm.last).unwrap_or(json!(null));
        v["resolution_metrics"] = json!(null);
        v
    };
    tracker.check(
        "cold_warm_explain_semantic_parity",
        cold_json == warm_json,
        format!("stripped cold == warm: {parity}", parity = cold_json == warm_json),
    );
    push_out(out, "explain_scale_warm", max_size as u64, warm, &world, None, String::new());

    // Mixed ratios over COMPLETE workload cycles. Every write uses a fresh
    // workload-prefixed idempotency key unique across ratios and cycles, so a
    // replayed write is structurally impossible — and counted if it happens.
    for (reads_per_write, label) in [(usize::MAX, "100:0"), (10usize, "10:1"), (1usize, "1:1")] {
        let write_cycles = match reads_per_write {
            usize::MAX => 0,
            10 => iters.div_ceil(10).max(1),
            _ => iters,
        };
        let planned_reads = match reads_per_write {
            usize::MAX => iters,
            10 => write_cycles * 10,
            _ => iters,
        };
        let planned_writes = write_cycles;
        let mut totals = Vec::new();
        let mut holds = Vec::new();
        let mut finalizes = Vec::new();
        let mut attempted_reads = 0usize;
        let mut measured_reads = 0usize;
        let mut attempted_writes = 0usize;
        let mut committed_writes = 0usize;
        let mut replayed_writes = 0usize;
        let mut write_errors = 0usize;
        let mut cold_reads = 0usize;
        let mut warm_reads = 0usize;
        let mut write_since_read = false;
        // Measured-read step — cold/warm classification is exact: a read is
        // cold iff a committed mutation invalidated the cache since the
        // previous read in this ratio series. Implemented as a macro-shaped
        // block rather than a closure so the borrow checker sees each state
        // access independently.
        macro_rules! measured_read {
            () => {{
                attempted_reads += 1;
                let (t, response) = timed_explain(&world.store, &target, AS_OF, true);
                if response.status == "ok" {
                    measured_reads += 1;
                    totals.push(t.total_ms);
                    holds.push(t.lock_hold_ms);
                    finalizes.push(t.finalize_ms);
                    if write_since_read {
                        cold_reads += 1;
                    } else {
                        warm_reads += 1;
                    }
                    write_since_read = false;
                }
            }};
        }
        if reads_per_write == usize::MAX {
            // 100:0 — pure read-only series, zero writes by construction.
            for _ in 0..iters {
                measured_read!();
            }
        } else {
            for cycle in 0..write_cycles {
                // One fresh committed write with a workload-unique key.
                attempted_writes += 1;
                let key = format!("mixw-{label}-{cycle}");
                let support = world.support("rev-mixed-support", "Mixed workload cycle support evidence");
                let spec = fact_spec(
                    &key, &format!("Mixwriter{label}-{cycle}"), "uses_toolchain",
                    &format!("mixed toolchain {label} {cycle}"), "single", "", "2025-01-02", vec![support],
                );
                {
                    let mut guard = world.store.lock().unwrap();
                    match facts::upsert_fact(&mut guard, &spec) {
                        Ok(receipt) if receipt.status == "already_present" => {
                            replayed_writes += 1;
                        }
                        Ok(_) => {
                            committed_writes += 1;
                            write_since_read = true;
                        }
                        Err(_) => {
                            write_errors += 1;
                        }
                    }
                }
                for _ in 0..reads_per_write {
                    measured_read!();
                }
            }
        }
        let counts = json!({
            "ratio": label,
            "attempted_reads": attempted_reads,
            "measured_reads": measured_reads,
            "attempted_writes": attempted_writes,
            "committed_writes": committed_writes,
            "replayed_writes": replayed_writes,
            "write_errors": write_errors,
            "cold_reads": cold_reads,
            "warm_reads": warm_reads,
        });
        tracker.check(
            "mixed ratio writes commit exactly once",
            committed_writes == planned_writes && replayed_writes == 0 && write_errors == 0,
            format!("ratio={label} committed={committed_writes}/{planned_writes} replayed={replayed_writes} errors={write_errors}"),
        );
        tracker.check(
            "mixed ratio measured reads present",
            measured_reads > 0 && measured_reads == planned_reads,
            format!("ratio={label} measured_reads={measured_reads}/{planned_reads}"),
        );
        let name: &'static str = match label {
            "100:0" => "explain_scale_ratio_100_0",
            "10:1" => "explain_scale_ratio_10_1",
            _ => "explain_scale_ratio_1_1",
        };
        let measured = totals.len();
        let mut fin_sorted = finalizes.clone();
        fin_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let fin50 = percentile(&fin_sorted, 50.0);
        let (p50, p95, p99, lh50, lh95) = summarize(totals, holds);
        out.push(WorkloadOut {
            name, size: max_size as u64, p50_ms: p50, p95_ms: p95, p99_ms: p99,
            lock_hold_p50_ms: lh50, lock_hold_p95_ms: lh95,
            finalize_p50_ms: fin50,
            db_bytes: db_bytes(&world.db), rss_kb: rss_kb(),
            size_ratio_vs_previous: None, latency_ratio_vs_previous: None, measured_samples: measured,
            note: format!("reads:writes = {label}; committed_writes={committed_writes} cold_reads={cold_reads} warm_reads={warm_reads}"),
            extra: Some(counts),
        });
    }
}

/// Family 11: concurrent reads and writes over the shared `Arc<Mutex<Store>>`
/// — write integrity is counted exactly (never discarded), the writer join is
/// asserted, and per-request lock hold must be strictly below total.
fn workload_concurrency(iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    let world = World::open();
    let n = 500usize;
    let sentences: Vec<String> = (0..n)
        .map(|i| format!("Worker{i} prefers schedule number {i}."))
        .collect();
    world.import("rev-conc", &sentences, "2025-01-01");
    let mut ids = Vec::with_capacity(n);
    for i in 0..n {
        let sentence = format!("Worker{i} prefers schedule number {i}");
        let support = world.support("rev-conc", &sentence);
        let spec = fact_spec(
            &format!("conc-{i}"), &format!("Worker{i}"), "prefers_schedule",
            &format!("schedule number {i}"), "single", "", "2025-01-02", vec![support],
        );
        ids.push(world.write(&spec));
    }
    for w in ids[..20].windows(2) {
        world.write_edge(&w[0], &w[1], "depends_on");
    }
    // Read target: the chain END. Targets mid-chain are depth-degraded by
    // construction (ids[10] sits 9 depends_on hops above the end — beyond
    // the depth budget — so it honestly resolves needs_recheck, never
    // active); the strict per-read oracle requires a target whose correct
    // answer IS active/grounded.
    let read_target_index = 19;

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let write_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let committed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let write_errors = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // The writer's grounding span: any real byte-span support — support
    // validation binds passage/span integrity, not object-text agreement.
    let writer_support = world.support("rev-conc", "Worker0 prefers schedule number 0");
    // One writer thread continuously writing fresh grounded singleton facts.
    let writer = {
        let store = world.store.clone();
        let stop = stop.clone();
        let counter = write_counter.clone();
        let committed = committed.clone();
        let write_errors = write_errors.clone();
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let i = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut guard = store.lock().unwrap();
                let spec = fact_spec(
                    &format!("concw-{i}"), &format!("Writer{i}"), "prefers_schedule",
                    &format!("written schedule {i}"), "single", "", "2025-01-03",
                    vec![writer_support.clone()],
                );
                // Write integrity is explicit: every upsert result is
                // classified — never discarded into a silent `let _`.
                match facts::upsert_fact(&mut guard, &spec) {
                    Ok(receipt) if receipt.status == "already_present" => {
                        write_errors.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(_) => {
                        committed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(_) => {
                        write_errors.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                drop(guard);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        })
    };

    // Reader threads: measure lock-wait and lock-hold per read under the
    // unified timing boundary, validating EVERY response against the exact
    // expected read shape — a concurrent regression returning a wrong fact,
    // a non-active belief or ungrounded evidence increments read_failures
    // and fails certification, even when intermittent.
    let mut reader_handles = Vec::new();
    for _ in 0..3 {
        let store = world.store.clone();
        let target = ids[read_target_index].clone();
        reader_handles.push(std::thread::spawn(move || {
            let mut waits = Vec::new();
            let mut holds = Vec::new();
            let mut totals = Vec::new();
            let mut finalizes = Vec::new();
            let mut read_failures = 0usize;
            for _ in 0..iters {
                let (t, response) = timed_explain(&store, &target, AS_OF, true);
                waits.push(t.lock_wait_ms);
                holds.push(t.lock_hold_ms);
                totals.push(t.total_ms);
                finalizes.push(t.finalize_ms);
                let valid = response.status == "ok"
                    && response.fact_id.as_deref() == Some(target.as_str())
                    && response.belief_status.as_deref() == Some("active")
                    && response.resolution.as_ref().is_some_and(|r| r.reason == "active" && r.evidence == "grounded");
                if !valid {
                    read_failures += 1;
                }
            }
            (waits, holds, totals, finalizes, read_failures)
        }));
    }
    let mut all_waits = Vec::new();
    let mut all_holds = Vec::new();
    let mut all_totals = Vec::new();
    let mut all_finalizes = Vec::new();
    let mut read_failures = 0usize;
    for handle in reader_handles {
        let (mut waits, mut holds, mut totals, mut finalizes, failures) = handle.join().expect("reader");
        all_waits.append(&mut waits);
        all_holds.append(&mut holds);
        all_totals.append(&mut totals);
        all_finalizes.append(&mut finalizes);
        read_failures += failures;
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let writer_joined = writer.join().is_ok();
    let committed_writes = committed.load(std::sync::atomic::Ordering::Relaxed);
    let write_error_count = write_errors.load(std::sync::atomic::Ordering::Relaxed);
    // Per-request invariant: EVERY read's lock hold is strictly below its own
    // total — resolution genuinely happens off-lock, per request, not merely
    // in aggregate percentile comparison.
    let paired = all_holds.len() == all_totals.len();
    let all_hold_below_total = paired && all_holds.iter().zip(&all_totals).all(|(h, t)| h < t);
    tracker.check(
        "concurrency writer integrity",
        writer_joined && committed_writes > 0 && write_error_count == 0,
        format!("join_ok={writer_joined} committed_writes={committed_writes} write_errors={write_error_count}"),
    );
    tracker.check(
        "concurrency per-request hold below total",
        all_hold_below_total && !all_holds.is_empty(),
        format!("all_hold_below_total={all_hold_below_total} samples={}", all_holds.len()),
    );
    tracker.check(
        "concurrency every read response valid",
        read_failures == 0,
        format!("read_failures={read_failures} of {} measured reads", all_totals.len()),
    );
    all_waits.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let wait50 = percentile(&all_waits, 50.0);
    let wait95 = percentile(&all_waits, 95.0);
    let measured = all_totals.len();
    let mut fin_sorted = all_finalizes.clone();
    fin_sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let fin50 = percentile(&fin_sorted, 50.0);
    let (p50, p95, p99, lh50, lh95) = summarize(all_totals, all_holds);
    out.push(WorkloadOut {
        name: "concurrent_reads_writes", size: n as u64,
        p50_ms: p50, p95_ms: p95, p99_ms: p99,
        lock_hold_p50_ms: lh50, lock_hold_p95_ms: lh95,
        finalize_p50_ms: fin50,
        db_bytes: db_bytes(&world.db), rss_kb: rss_kb(),
        size_ratio_vs_previous: None, latency_ratio_vs_previous: None, measured_samples: measured,
        note: format!("3 readers + 1 writer; reader lock_wait_p50_ms={wait50:.3} lock_wait_p95_ms={wait95:.3}; committed_writes={committed_writes} all_hold_below_total={all_hold_below_total}"),
        extra: Some(json!({
            "committed_writes": committed_writes,
            "write_errors": write_error_count,
            "writer_joined": writer_joined,
            "all_hold_below_total": all_hold_below_total,
            "read_failures": read_failures,
            "lock_wait_p50_ms": (wait50 * 1000.0).round() / 1000.0,
            "lock_wait_p95_ms": (wait95 * 1000.0).round() / 1000.0,
        })),
    });
}

/// Family 12: restart and rebuild_index derived-index recovery overhead —
/// close, reopen, rebuild, then verify COMPLETE deterministic response
/// equality against the pre-restart baseline. A parity mismatch is a
/// correctness failure, never a silent green row.
fn workload_restart_rebuild(sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    let _ = iters;
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let sentences: Vec<String> = (0..max_size)
        .map(|i| format!("Restarter{i} prefers beverage number {i}."))
        .collect();
    world.import("rev-restart", &sentences, "2025-01-01");
    for i in 0..max_size {
        let sentence = format!("Restarter{i} prefers beverage number {i}");
        let support = world.support("rev-restart", &sentence);
        let spec = fact_spec(
            &format!("rst-{i}"), &format!("Restarter{i}"), "prefers_beverage",
            &format!("beverage number {i}"), "single", "", "2025-01-02", vec![support],
        );
        world.write(&spec);
    }
    // Baseline read before restart.
    let baseline = {
        let guard = world.store.lock().unwrap();
        let snapshot = facts::fact_search_snapshot(&guard, &["alpha".to_string()], "beverage", AS_OF, "", false).expect("snapshot");
        drop(guard);
        serde_json::to_value(snapshot.rank(10).expect("rank")).unwrap_or(json!(null))
    };
    // Restart: close the store handle completely, reopen the same file,
    // rebuild the index. The temp directory stays alive in `_dir` — only the
    // SQLite handle cycles, exactly the service restart path.
    let World { _dir, db, store: store_arc } = world;
    let store = Arc::try_unwrap(store_arc)
        .unwrap_or_else(|_| panic!("restart workload must hold the only store reference"))
        .into_inner()
        .unwrap();
    drop(store);
    let t0 = Instant::now();
    let store = Store::open(&db).expect("reopen");
    let reopen_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t1 = Instant::now();
    store.rebuild_index().expect("rebuild");
    let rebuild_ms = t1.elapsed().as_secs_f64() * 1000.0;
    // Parity: the post-rebuild read must equal the pre-restart baseline
    // EXACTLY — complete deterministic response equality, decomposed into
    // explicit sub-checks so a mismatch localizes immediately.
    let shared = Arc::new(Mutex::new(store));
    let after = {
        let guard = shared.lock().unwrap();
        let snapshot = facts::fact_search_snapshot(&guard, &["alpha".to_string()], "beverage", AS_OF, "", false).expect("snapshot");
        drop(guard);
        serde_json::to_value(snapshot.rank(10).expect("rank")).unwrap_or(json!(null))
    };
    let facts_equal = baseline["facts"] == after["facts"];
    let citations_of = |v: &Value| -> Vec<Value> {
        v["facts"].as_array().map(|rows| rows.iter().map(|f| f["citations"].clone()).collect()).unwrap_or_default()
    };
    let citations_equal = citations_of(&baseline) == citations_of(&after);
    let ordering_of = |v: &Value| -> Vec<String> {
        v["facts"].as_array().map(|rows| rows.iter().filter_map(|f| f["fact_id"].as_str().map(String::from)).collect()).unwrap_or_default()
    };
    let ordering_equal = ordering_of(&baseline) == ordering_of(&after);
    let alerts_equal = baseline["stale_premise_alerts"] == after["stale_premise_alerts"];
    let parity = baseline == after;
    tracker.check(
        "restart full deterministic response equality",
        parity && facts_equal && citations_equal && ordering_equal && alerts_equal,
        format!("parity={parity} facts_equal={facts_equal} citations_equal={citations_equal} ordering_equal={ordering_equal} alerts_equal={alerts_equal}"),
    );
    // Surface reopen+rebuild as a workload row: one iteration, no lock split
    // (recovery is an offline administrative operation).
    let total = reopen_ms + rebuild_ms;
    let db_size = db_bytes(&db);
    out.push(WorkloadOut {
        name: "restart_rebuild_index", size: max_size as u64,
        p50_ms: total, p95_ms: total, p99_ms: total,
        lock_hold_p50_ms: 0.0, lock_hold_p95_ms: 0.0,
        finalize_p50_ms: 0.0,
        db_bytes: db_size, rss_kb: rss_kb(),
        size_ratio_vs_previous: None, latency_ratio_vs_previous: None, measured_samples: 1,
        note: format!("reopen_ms={reopen_ms:.2} rebuild_ms={rebuild_ms:.2} read_parity={parity}"),
        extra: Some(json!({
            "restart": {
                "reopen_ms": (reopen_ms * 1000.0).round() / 1000.0,
                "rebuild_ms": (rebuild_ms * 1000.0).round() / 1000.0,
                "parity": parity,
                "facts_equal": facts_equal,
                "citations_equal": citations_equal,
                "ordering_equal": ordering_equal,
                "alerts_equal": alerts_equal,
            }
        })),
    });
}

/// Civil date `days` after 2020-01-01 — deterministic distinct valid_from
/// strings for long singleton histories (fixed 28-day months keep every
/// date valid while preserving strict epoch ordering).
fn history_date(days: usize) -> String {
    let year = 2020 + days / (28 * 12);
    let month = (days / 28) % 12 + 1;
    let day = days % 28 + 1;
    format!("{year:04}-{month:02}-{day:02}")
}

/// B4 family: longitudinal singleton history — ONE slot rewritten with up
/// to 4,000 distinct canonical values, certifying the participation-indexed
/// timeline projection stays linear in history length. The ladder is
/// bounded by max_size so smoke runs stay small; with fewer rungs than the
/// full ladder the smallest available rung still exercises the shape.
fn workload_singleton_history(sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let ladder: Vec<usize> = [500usize, 1000, 2000, 4000].into_iter().filter(|&s| s <= max_size).collect();
    let ladder = if ladder.is_empty() { vec![max_size] } else { ladder };
    let max = *ladder.iter().max().unwrap();
    // One grounding revision: value i's sentence is distinct, so every write
    // carries its own support span.
    let sentences: Vec<String> = (0..max)
        .map(|i| format!("Historian resides in city number {i} during survey {i}."))
        .collect();
    world.import("rev-history", &sentences, "2020-01-01");
    let mut ids = Vec::with_capacity(max);
    let mut written = 0usize;
    let mut prev: Option<(u64, f64)> = None;
    for &rung in &ladder {
        while written < rung {
            let i = written;
            let sentence = format!("Historian resides in city number {i} during survey {i}");
            let support = world.support("rev-history", &sentence);
            let spec = fact_spec(
                &format!("hist-{i}"), "Historian", "resides_in", &format!("city number {i}"),
                "single", "", &history_date(i), vec![support],
            );
            ids.push(world.write(&spec));
            written += 1;
        }
        let current = ids[rung - 1].clone();
        // Per-iteration oracle: the current value of the history explains
        // active/grounded on EVERY measured read.
        let series = measure_explain(&world.store, &current, "2045-01-01", iters,
            |r| r.status == "ok" && r.belief_status.as_deref() == Some("active")
                && r.resolution.as_ref().is_some_and(|res| res.reason == "active" && res.temporal == "in_window"));
        tracker.check(
            "singleton_history current value active",
            series.last.status == "ok" && series.last.belief_status.as_deref() == Some("active"),
            format!("rung={rung} status={} belief={:?}", series.last.status, series.last.belief_status),
        );
        tracker.check(
            "singleton_history every measured read valid",
            series.invalid_samples == 0,
            format!("rung={rung} invalid_samples={}", series.invalid_samples),
        );
        prev = push_out(out, "singleton_history_explain", rung as u64, series, &world, prev,
            format!("one singleton slot with {rung} distinct canonical values; B1 linear-projection certification"));
    }
}

/// B4 family: unrelated-revision scaling — one unchanged target fact plus
/// an growing population of independent revisions/facts the read never
/// uses. This honestly quantifies the inherited O(eligible_revisions)
/// eligibility-metadata cost of every warm explain: fact/edge resolution
/// work is closure-bounded, but the eligibility snapshot is not.
fn workload_unrelated_revisions(sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>, tracker: &mut CorrectnessTracker) {
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let ladder: Vec<usize> = [100usize, 500, 1000, 2500, 5000].into_iter().filter(|&s| s <= max_size).collect();
    let ladder = if ladder.is_empty() { vec![max_size] } else { ladder };
    let max = *ladder.iter().max().unwrap();
    // The unchanged target.
    world.import("rev-unrel-target", &["TargetPerson holds the fixed target role.".to_string()], "2025-01-01");
    let target_support = world.support("rev-unrel-target", "TargetPerson holds the fixed target role");
    let target = world.write(&fact_spec(
        "unrel-target", "TargetPerson", "holds_role", "the fixed target role",
        "single", "", "2025-01-02", vec![target_support],
    ));
    // Shared noise corpus: one revision per unrelated fact keeps revision
    // count itself the scaling dimension.
    let noise_sentences: Vec<String> = (0..max)
        .map(|i| format!("Unrelated{i} carries noise artifact {i}."))
        .collect();
    let mut built = 0usize;
    let mut prev: Option<(u64, f64)> = None;
    for &rung in &ladder {
        while built < rung {
            let i = built;
            // Each unrelated fact lives in its OWN revision — the ladder
            // dimension is the eligible-revision population exactly.
            let revision = format!("rev-unrel-{i}");
            world.import(&revision, std::slice::from_ref(&noise_sentences[i]), "2025-01-01");
            let support = world.support(&revision, &noise_sentences[i]);
            world.write(&fact_spec(
                &format!("unrel-{i}"), &format!("Unrelated{i}"), "carries_artifact", &format!("noise artifact {i}"),
                "single", "", "2025-01-02", vec![support],
            ));
            built += 1;
        }
        // Per-iteration oracle: the unchanged target resolves identically at
        // every rung — active, grounded, the same fact id.
        let series = measure_explain(&world.store, &target, AS_OF, iters,
            |r| r.status == "ok" && r.belief_status.as_deref() == Some("active")
                && r.resolution.as_ref().is_some_and(|res| res.reason == "active" && res.evidence == "grounded"));
        tracker.check(
            "explain_unrelated_revisions target stable",
            series.last.status == "ok" && series.last.fact_id.as_deref() == Some(target.as_str()) && series.invalid_samples == 0,
            format!("rung={rung} status={} invalid_samples={}", series.last.status, series.invalid_samples),
        );
        prev = push_out(out, "explain_unrelated_revisions", rung as u64, series, &world, prev,
            format!("{rung} unrelated revisions + 1 unchanged target; quantifies residual O(eligible_revisions) cost"));
    }
}

/// Run every workload family and return the stable report object plus the
/// correctness outcome that decides the process exit code.
pub fn run_factscale(sizes: &[usize], iters: usize) -> (Value, i32) {
    // Neural inference is disabled for deterministic graph/SQL measurement:
    // redirect the model directories before any model loads so every write
    // and read exercises pure SQLite/truth-maintenance cost. The report
    // records this explicitly.
    // SAFETY-RELEVANT NOTE: this process never serves real traffic — env
    // redirection is benchmark-local and documented in the report.
    for suffix in ["EMBEDDER_MODEL_DIR", "RERANKER_MODEL_DIR", "QA_VERIFIER_MODEL_DIR"] {
        // mem-brand resolution prefers the MEM_ spelling, so redirecting the
        // primary name is sufficient even when a legacy spelling is present.
        std::env::set_var(format!("MEM_{suffix}"), "/nonexistent/factscale-no-models");
    }
    // Strip every requirement guard in both spellings: a inherited
    // MEM_REQUIRE_*=1 must never force a model load inside a benchmark that
    // certifies pure SQL/truth-maintenance scaling.
    for suffix in ["REQUIRE_EMBEDDER", "REQUIRE_RERANKER", "REQUIRE_QA_VERIFIER"] {
        std::env::remove_var(format!("MEM_{suffix}"));
        std::env::remove_var(format!("GANESH_{suffix}"));
    }
    // Hard certification gate: the lazy model OnceLocks must resolve to
    // unavailable. Because main dispatches fact-scale before any requirement
    // enforcement, these calls are the FIRST time the models initialize —
    // against the redirected directories — so a failure here means the
    // isolation genuinely broke, not that the check is vacuous.
    assert!(
        !mem_core::embed::available() && !mem_core::rerank::available() && !mem_core::qa_verify::available(),
        "fact-scale must run with neural inference genuinely disabled"
    );

    let mut tracker = CorrectnessTracker::new();
    let mut workloads: Vec<WorkloadOut> = Vec::new();
    workload_independent_singletons(sizes, iters, &mut workloads, &mut tracker);
    workload_multi_rows("memberships", "membership", sizes, iters, &mut workloads, &mut tracker);
    workload_multi_rows("episodes", "episode", sizes, iters, &mut workloads, &mut tracker);
    workload_deep_assertions(&[sizes.iter().copied().max().unwrap_or(1000).min(1000)], iters, &mut workloads, &mut tracker);
    workload_wide_hub(iters, &mut workloads, &mut tracker);
    workload_deep_chains(iters, &mut workloads, &mut tracker);
    workload_diamonds(iters, &mut workloads, &mut tracker);
    workload_cycles(iters, &mut workloads, &mut tracker);
    workload_partial_withdrawal(iters, &mut workloads, &mut tracker);
    workload_explain_at_scale(sizes, iters, &mut workloads, &mut tracker);
    workload_singleton_history(sizes, iters, &mut workloads, &mut tracker);
    workload_unrelated_revisions(sizes, iters, &mut workloads, &mut tracker);
    workload_concurrency(iters, &mut workloads, &mut tracker);
    workload_restart_rebuild(sizes, iters, &mut workloads, &mut tracker);

    let rows: Vec<Value> = workloads
        .iter()
        .map(|w| {
            let mut row = json!({
                "workload": w.name,
                "size": w.size,
                "p50_ms": (w.p50_ms * 1000.0).round() / 1000.0,
                "p95_ms": (w.p95_ms * 1000.0).round() / 1000.0,
                "p99_ms": (w.p99_ms * 1000.0).round() / 1000.0,
                "lock_hold_p50_ms": (w.lock_hold_p50_ms * 1000.0).round() / 1000.0,
                "lock_hold_p95_ms": (w.lock_hold_p95_ms * 1000.0).round() / 1000.0,
                "finalize_p50_ms": (w.finalize_p50_ms * 1000.0).round() / 1000.0,
                "db_bytes": w.db_bytes,
                "rss_kb": w.rss_kb,
                "size_ratio_vs_previous": w.size_ratio_vs_previous.map(|r| (r * 1000.0).round() / 1000.0),
                "latency_ratio_vs_previous": w.latency_ratio_vs_previous.map(|r| (r * 1000.0).round() / 1000.0),
                "measured_samples": w.measured_samples,
                "note": w.note,
            });
            if let Some(extra) = &w.extra {
                for (key, value) in extra.as_object().into_iter().flatten() {
                    row[key] = value.clone();
                }
            }
            row
        })
        .collect();

    // Verdict composition: correctness failure dominates; incomplete means
    // any workload row failed to produce measured samples at all — the
    // benchmark never silently certifies empty measurement.
    let zero_sample_rows: Vec<&str> = workloads
        .iter()
        .filter(|w| w.measured_samples == 0)
        .map(|w| w.name)
        .collect();
    let (verdict, exit_code) = if !tracker.failures.is_empty() {
        ("FAIL", 1)
    } else if !zero_sample_rows.is_empty() {
        ("INCOMPLETE", 3)
    } else {
        ("PASS", 0)
    };

    let report = json!({
        "kind": "fact-scale-result.v1",
        "provider_calls": 0,
        "neural_inference": "disabled",
        "memory_note": "rss_kb is post-workload process RSS (not peak); db_bytes measures the main .db file excluding -wal",
        "percentile_note": "nearest-rank percentiles; small --iters (e.g. 7) are smoke/dev profiles where p95/p99 equal max — use --iters 30+ for tail characterization",
        "verdict": verdict,
        "correctness": {
            "checks_total": tracker.total,
            "checks_passed": tracker.passed,
            "failures": tracker.failures,
        },
        "sizes": sizes,
        "iters": iters,
        "warmup_per_workload": 1,
        "workloads": rows,
    });
    (report, exit_code)
}

/// Human summary table printed alongside the machine object.
fn print_summary(report: &Value) {
    println!();
    println!("fact-scale summary (ms):");
    println!("{:<34} {:>8} {:>9} {:>9} {:>9} {:>9} {:>9} {:>7}", "workload", "size", "p50", "p95", "p99", "hold_p50", "hold_p95", "lat/r");
    for row in report["workloads"].as_array().cloned().unwrap_or_default() {
        println!(
            "{:<34} {:>8} {:>9.2} {:>9.2} {:>9.2} {:>9.2} {:>9.2} {:>7}",
            row["workload"].as_str().unwrap_or(""),
            row["size"].as_u64().unwrap_or(0),
            row["p50_ms"].as_f64().unwrap_or(0.0),
            row["p95_ms"].as_f64().unwrap_or(0.0),
            row["p99_ms"].as_f64().unwrap_or(0.0),
            row["lock_hold_p50_ms"].as_f64().unwrap_or(0.0),
            row["lock_hold_p95_ms"].as_f64().unwrap_or(0.0),
            row["latency_ratio_vs_previous"].as_f64().map(|r| format!("{r:.2}")).unwrap_or_else(|| "-".into()),
        );
    }
    println!();
    println!(
        "verdict: {} (correctness {}/{})",
        report["verdict"].as_str().unwrap_or("?"),
        report["correctness"]["checks_passed"].as_u64().unwrap_or(0),
        report["correctness"]["checks_total"].as_u64().unwrap_or(0),
    );
    for failure in report["correctness"]["failures"].as_array().cloned().unwrap_or_default() {
        println!("  FAIL: {}", failure.as_str().unwrap_or(""));
    }
    println!();
}

/// Strict CLI validation (A8): parsed arguments are validated BEFORE any
/// store is constructed, so invalid input exits 2 with a clear message and
/// never panics with exit 101.
fn validate_factscale_args(sizes: &[usize], iters: usize) -> Result<(), String> {
    if sizes.is_empty() {
        return Err("--sizes must be non-empty".to_string());
    }
    for (i, &size) in sizes.iter().enumerate() {
        if size < 1 {
            return Err(format!("--sizes entry at position {} must be >= 1, got {size}", i + 1));
        }
        if i > 0 && size <= sizes[i - 1] {
            return Err(format!("--sizes must be strictly increasing: sizes[{}]={} is not below sizes[{}]={}", i - 1, sizes[i - 1], i, size));
        }
    }
    if iters < 1 {
        return Err(format!("--iters must be >= 1, got {iters}"));
    }
    Ok(())
}

/// CLI entry: `mem-bench fact-scale [--out <path>] [--sizes <csv>] [--iters <n>]`.
/// Unknown arguments exit 2, matching the harness-wide contract.
pub fn cli(args: &[String]) -> i32 {
    let mut out_path: Option<String> = None;
    let mut sizes: Vec<usize> = vec![500, 1000, 2000, 4000, 10000];
    let mut iters: usize = 7;
    let mut j = 0;
    while j < args.len() {
        match args[j].as_str() {
            "--out" => {
                out_path = match args.get(j + 1) { Some(v) => Some(v.clone()), None => { eprintln!("--out requires a value"); return 2; } };
                j += 2;
            }
            "--sizes" => {
                let csv = match args.get(j + 1) { Some(v) => v.clone(), None => { eprintln!("--sizes requires a value"); return 2; } };
                sizes = match csv.split(',').map(|s| s.trim().parse::<usize>()).collect::<Result<Vec<_>, _>>() {
                    Ok(v) if !v.is_empty() => v,
                    _ => { eprintln!("--sizes requires a comma-separated list of positive integers"); return 2; }
                };
                j += 2;
            }
            "--iters" => {
                iters = match args.get(j + 1).and_then(|v| v.parse().ok()) { Some(v) => v, None => { eprintln!("--iters requires a numeric value"); return 2; } };
                j += 2;
            }
            other => { eprintln!("unknown argument: {other}"); return 2; }
        }
    }
    if let Err(message) = validate_factscale_args(&sizes, iters) {
        eprintln!("invalid fact-scale arguments: {message}");
        return 2;
    }
    let (report, exit_code) = run_factscale(&sizes, iters);
    print_summary(&report);
    println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    if let Some(path) = out_path {
        if let Err(e) = std::fs::write(&path, serde_json::to_string_pretty(&report).unwrap_or_default()) {
            eprintln!("failed to write {path}: {e}");
            return 1;
        }
    }
    exit_code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_helper_nearest_rank() {
        let v: Vec<f64> = (1..=100).map(|i| i as f64).collect();
        assert_eq!(percentile(&v, 50.0), 50.0);
        assert_eq!(percentile(&v, 95.0), 95.0);
        assert_eq!(percentile(&v, 99.0), 99.0);
        assert_eq!(percentile(&v, 100.0), 100.0);
        assert_eq!(percentile(&[], 50.0), 0.0);
        let one = vec![42.0];
        assert_eq!(percentile(&one, 99.0), 42.0);
    }

    #[test]
    fn cli_rejects_unknown_arguments() {
        let args = vec!["--bogus".to_string()];
        assert_eq!(cli(&args), 2, "unknown flag exits 2");
    }

    #[test]
    fn cli_rejects_missing_values() {
        assert_eq!(cli(&["--out".to_string()]), 2);
        assert_eq!(cli(&["--sizes".to_string()]), 2);
        assert_eq!(cli(&["--iters".to_string()]), 2);
        assert_eq!(cli(&["--sizes".to_string(), "abc".to_string()]), 2);
        assert_eq!(cli(&["--sizes".to_string(), "".to_string()]), 2);
    }

    #[test]
    fn cli_validation_rejects_zero_size() {
        // `--sizes 0`: a zero-sized workload is no measurement at all.
        assert!(validate_factscale_args(&[0], 7).is_err());
        assert!(validate_factscale_args(&[500, 0, 1000], 7).is_err());
    }

    #[test]
    fn cli_validation_rejects_zero_iters() {
        // `--iters 0`: zero measured iterations would silently certify
        // nothing — invalid input, exit 2, never a benchmark run.
        assert!(validate_factscale_args(&[500], 0).is_err());
    }

    #[test]
    fn cli_validation_rejects_decreasing_sizes() {
        // `--sizes 1000,500`: doubling ratios require strict increase.
        assert!(validate_factscale_args(&[1000, 500], 7).is_err());
    }

    #[test]
    fn cli_validation_rejects_equal_sizes() {
        // `--sizes 500,500`: equal neighbours are not strictly increasing.
        assert!(validate_factscale_args(&[500, 500], 7).is_err());
    }

    #[test]
    fn cli_validation_accepts_minimal_valid_input() {
        // `--iters 1` is the minimum valid measurement series.
        assert!(validate_factscale_args(&[500], 1).is_ok());
        assert!(validate_factscale_args(&[1], 1).is_ok());
        assert!(validate_factscale_args(&[500, 1000, 10000], 7).is_ok());
    }

    #[test]
    fn factscale_iters_exceed_max_size() {
        // B3: mixed-ratio write cycles must ground in the dedicated
        // mixed-support revision, never index into the scale corpus —
        // `--sizes 10 --iters 11` (more iterations than facts) runs the
        // whole suite cleanly with verdict PASS, exit 0.
        let (report, exit_code) = run_factscale(&[10], 11);
        assert_eq!(exit_code, 0, "iters > max_size must not panic or fail: {}", report["correctness"]["failures"]);
        assert_eq!(report["verdict"].as_str(), Some("PASS"), "{report}");
    }

    #[test]
    fn factscale_one_fact_default_iterations() {
        // B3: `--sizes 1 --iters 7` — the minimal store — runs cleanly:
        // every workload family degenerates honestly instead of panicking
        // on missing corpus sentences.
        let (report, exit_code) = run_factscale(&[1], 7);
        assert_eq!(exit_code, 0, "single-fact store must run cleanly: {}", report["correctness"]["failures"]);
        assert_eq!(report["verdict"].as_str(), Some("PASS"), "{report}");
    }

    #[test]
    fn cli_invalid_input_exits_2_never_panics() {
        // End-to-end through the CLI surface: invalid combinations exit 2
        // BEFORE any store construction — no panic, no exit 101.
        assert_eq!(cli(&["--sizes".to_string(), "0".to_string()]), 2);
        assert_eq!(cli(&["--iters".to_string(), "0".to_string()]), 2);
        assert_eq!(cli(&["--sizes".to_string(), "1000,500".to_string()]), 2);
        assert_eq!(cli(&["--sizes".to_string(), "500,500".to_string()]), 2);
    }
}
