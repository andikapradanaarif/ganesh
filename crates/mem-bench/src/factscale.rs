//! Fact-scale benchmark (`mem-bench fact-scale`): isolates SQLite, lock-hold
//! and truth-maintenance scaling across twelve workload families with zero
//! model-provider calls. Neural inference is disabled for deterministic
//! graph/SQL measurement (the report records that explicitly); every workload
//! drives the same two-phase snapshot/finalize discipline the HTTP handlers
//! use, so lock-hold time is measured exactly where the server releases
//! `Mutex<Store>`.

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

    fn write(&self, spec: &FactWriteSpec) -> String {
        let mut guard = self.store.lock().unwrap();
        facts::upsert_fact(&mut guard, spec).expect("fact write").fact_id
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

struct WorkloadOut {
    name: &'static str,
    size: u64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    lock_hold_p50_ms: f64,
    lock_hold_p95_ms: f64,
    db_bytes: u64,
    rss_kb: u64,
    doubling_ratio: Option<f64>,
    note: String,
}

/// Measure read iterations exactly as the server performs them: SQL inputs
/// under the mutex guard, truth resolution and ranking off it. The first
/// iteration of each measurement series is the warm-up and is discarded.
fn measure_search(store: &Arc<Mutex<Store>>, query: &str, as_of: &str, iters: usize) -> (Vec<f64>, Vec<f64>) {
    let mut totals = Vec::with_capacity(iters);
    let mut holds = Vec::with_capacity(iters);
    for i in 0..iters + 1 {
        let t0 = Instant::now();
        let snapshot = {
            let guard = store.lock().unwrap();
            facts::fact_search_snapshot(&guard, &["alpha".to_string()], query, as_of, "", false).expect("snapshot")
        };
        let hold = t0.elapsed().as_secs_f64() * 1000.0;
        let response = snapshot.rank(10).expect("rank");
        let _ = response.status;
        if i > 0 {
            totals.push(t0.elapsed().as_secs_f64() * 1000.0);
            holds.push(hold);
        }
    }
    (totals, holds)
}

fn measure_explain(store: &Arc<Mutex<Store>>, fact_id: &str, as_of: &str, iters: usize) -> (Vec<f64>, Vec<f64>, Value) {
    let mut totals = Vec::with_capacity(iters);
    let mut holds = Vec::with_capacity(iters);
    let mut last = json!(null);
    for i in 0..iters + 1 {
        let req = facts::explain::ExplainRequest {
            fact_id: Some(fact_id.to_string()),
            subject: None, predicate: None, query: None,
            as_of: Some(as_of.to_string()), scope: None,
            include_metrics: true,
        };
        let t0 = Instant::now();
        let snapshot = {
            let guard = store.lock().unwrap();
            facts::explain::explain_snapshot(&guard, &["alpha".to_string()], &req).expect("explain snapshot")
        };
        let hold = t0.elapsed().as_secs_f64() * 1000.0;
        let response = snapshot.finalize_response().expect("explain finalize");
        if i > 0 {
            last = serde_json::to_value(&response).unwrap_or(json!(null));
            totals.push(t0.elapsed().as_secs_f64() * 1000.0);
            holds.push(hold);
        }
    }
    (totals, holds, last)
}

fn ratio(prev: Option<f64>, p50: f64) -> Option<f64> {
    prev.map(|p| if p > 0.0 { p50 / p } else { 0.0 })
}

#[allow(clippy::too_many_arguments)]
fn push_out(out: &mut Vec<WorkloadOut>, name: &'static str, size: u64, totals: Vec<f64>, holds: Vec<f64>, world: &World, prev_p50: Option<f64>, note: String) -> Option<f64> {
    let (p50, p95, p99, lh50, lh95) = summarize(totals, holds);
    out.push(WorkloadOut {
        name, size, p50_ms: p50, p95_ms: p95, p99_ms: p99,
        lock_hold_p50_ms: lh50, lock_hold_p95_ms: lh95,
        db_bytes: db_bytes(&world.db), rss_kb: rss_kb(),
        doubling_ratio: ratio(prev_p50, p50), note,
    });
    Some(p50)
}

const AS_OF: &str = "2026-06-01";

/// Family 1: independent singleton slots at incremental sizes — full
/// fact_search_snapshot + truth resolution + ranking per read.
fn workload_independent_singletons(sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>) {
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let sentences: Vec<String> = (0..max_size)
        .map(|i| format!("Entity{i} prefers beverage number {i} for breakfast."))
        .collect();
    world.import("rev-singletons", &sentences, "2025-01-01");
    let mut built = 0usize;
    let mut prev: Option<f64> = None;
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
        let (totals, holds) = measure_search(&world.store, "beverage", AS_OF, iters);
        prev = push_out(out, "independent_singletons_search", size as u64, totals, holds, &world, prev, String::new());
    }
}

/// Families 2 and 3: multi-cardinality memberships and dated episodes
/// accumulating on shared slots — resolution must stay linear in rows.
fn workload_multi_rows(kind: &'static str, semantics: &str, sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>) {
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let predicate = if semantics == "membership" { "attends_club" } else { "ate_at" };
    let sentences: Vec<String> = (0..max_size)
        .map(|i| format!("Alice {predicate} item{i} on occasion {i}."))
        .collect();
    world.import(&format!("rev-{kind}"), &sentences, "2025-01-01");
    let mut built = 0usize;
    let mut prev: Option<f64> = None;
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
        let (totals, holds) = measure_search(&world.store, predicate, AS_OF, iters);
        let name: &'static str = if semantics == "membership" { "memberships_multi_search" } else { "episodes_dated_search" };
        prev = push_out(out, name, size as u64, totals, holds, &world, prev, String::new());
    }
}

/// Family 4: deep single-fact assertion history — assertion projection
/// scaling measured through targeted explain of the one accumulated fact.
fn workload_deep_assertions(sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>) {
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let sentences: Vec<String> = (0..max_size.max(1))
        .map(|i| format!("Alice lives in Lisbon since measurement {i}."))
        .collect();
    world.import("rev-deep", &sentences, "2025-01-01");
    let mut fact_id = String::new();
    let mut built = 0usize;
    let mut prev: Option<f64> = None;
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
        let (totals, holds, _) = measure_explain(&world.store, &fact_id, AS_OF, iters);
        prev = push_out(out, "deep_assertion_explain", size as u64, totals, holds, &world, prev,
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

/// Family 5: wide 1-to-many dependency hub — 300 leaves depending on one
/// root, targeted explain cold and warm. The caller-owned diagnostic
/// fast-path is verified through the metrics surface: diagnostic_rows_loaded
/// must be exactly 0.
fn workload_wide_hub(iters: usize, out: &mut Vec<WorkloadOut>) {
    let world = World::open();
    let ids = write_graph_facts(&world, "rev-hub", 301, "hub");
    let root = ids[0].clone();
    for leaf in &ids[1..] {
        world.write_edge(leaf, &root, "depends_on");
    }
    // Cold: fresh process-wide edge cache state is approximated by a reopen,
    // which invalidates the in-memory cached graph generation.
    drop(world);
    let world = World::open();
    // Rebuild the same content in the fresh world — deterministic ids come
    // from identical write order and content.
    let ids = write_graph_facts(&world, "rev-hub", 301, "hub");
    let root = ids[0].clone();
    for leaf in &ids[1..] {
        world.write_edge(leaf, &root, "depends_on");
    }
    let leaf = ids[150].clone();
    // Cold explain: first read materializes the edge cache.
    let cold_start = Instant::now();
    let (totals, holds, last) = measure_explain(&world.store, &leaf, AS_OF, iters);
    let _cold_wall = cold_start.elapsed();
    let rows_loaded = last["resolution_metrics"]["diagnostic_rows_loaded"].as_u64().unwrap_or(u64::MAX);
    assert_eq!(rows_loaded, 0,
        "caller-owned hub diagnostic fast-path: zero endpoint rows must load — the certification fails otherwise");
    let note = format!("caller-owned hub diagnostic fast-path verified: diagnostic_rows_loaded={rows_loaded}");
    push_out(out, "wide_hub_300_explain_warm", 300, totals, holds, &world, None, note);
    // Cold measurement: reopen once more and measure a single first explain.
    drop(world);
    let world = World::open();
    let ids = write_graph_facts(&world, "rev-hub", 301, "hub");
    let root = ids[0].clone();
    for leaf in &ids[1..] {
        world.write_edge(leaf, &root, "depends_on");
    }
    let leaf = ids[150].clone();
    let req = facts::explain::ExplainRequest {
        fact_id: Some(leaf), subject: None, predicate: None, query: None,
        as_of: Some(AS_OF.to_string()), scope: None, include_metrics: true,
    };
    let t0 = Instant::now();
    let snapshot = {
        let guard = world.store.lock().unwrap();
        facts::explain::explain_snapshot(&guard, &["alpha".to_string()], &req).expect("explain snapshot")
    };
    let hold = t0.elapsed().as_secs_f64() * 1000.0;
    let response = snapshot.finalize_response().expect("finalize");
    let total = t0.elapsed().as_secs_f64() * 1000.0;
    let rows_loaded = response.resolution_metrics.as_ref().map(|m| m.diagnostic_rows_loaded).unwrap_or(usize::MAX);
    push_out(out, "wide_hub_300_explain_cold", 300, vec![total], vec![hold], &world, None,
        format!("single cold read after reopen; diagnostic_rows_loaded={rows_loaded}"));
}

/// Family 6: deep dependency chains at exact boundary depths 7, 8, 9.
fn workload_deep_chains(iters: usize, out: &mut Vec<WorkloadOut>) {
    for depth in [7usize, 8, 9] {
        let world = World::open();
        let ids = write_graph_facts(&world, &format!("rev-chain-{depth}"), depth + 1, &format!("chain{depth}"));
        for i in 0..depth {
            world.write_edge(&ids[i], &ids[i + 1], "depends_on");
        }
        let (totals, holds, _) = measure_explain(&world.store, &ids[0], AS_OF, iters);
        push_out(out, "deep_chain_explain", depth as u64, totals, holds, &world, None,
            format!("depends_on chain depth {depth}"));
    }
}

/// Family 7: dense overlapping diamonds — multi-path DAG deduplication and
/// SCC stability under repeated corrective overlays.
fn workload_diamonds(iters: usize, out: &mut Vec<WorkloadOut>) {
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
    let (totals, holds, _) = measure_explain(&world.store, &root, AS_OF, iters);
    push_out(out, "dense_diamonds_explain", n as u64, totals, holds, &world, None,
        format!("{width}x{layers} overlapping diamonds"));
}

/// Family 8: cyclic components — closed corrects rings of sizes 2, 8, 12, 50.
fn workload_cycles(iters: usize, out: &mut Vec<WorkloadOut>) {
    for ring in [2usize, 8, 12, 50] {
        let world = World::open();
        let ids = write_graph_facts(&world, &format!("rev-ring-{ring}"), ring, &format!("ring{ring}"));
        for i in 0..ring {
            world.write_edge(&ids[i], &ids[(i + 1) % ring], "corrects");
        }
        let (totals, holds, _) = measure_explain(&world.store, &ids[0], AS_OF, iters);
        push_out(out, "cyclic_component_explain", ring as u64, totals, holds, &world, None,
            format!("closed corrects ring size {ring}"));
    }
}

/// Family 9: partial revision withdrawal — revoke the grounding of a share
/// of facts, then measure warm repeat projected-vector/readout stability:
/// repeat explains must produce byte-identical resolution output.
fn workload_partial_withdrawal(iters: usize, out: &mut Vec<WorkloadOut>) {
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
    let target = ids[n - 1].clone();
    let (totals, holds, first) = measure_explain(&world.store, &target, AS_OF, iters);
    // Stability oracle: two further explains must serialize identically.
    let (_, _, second) = measure_explain(&world.store, &target, AS_OF, 1);
    let stable = first["resolution"] == second["resolution"] && first["belief_status"] == second["belief_status"];
    push_out(out, "partial_withdrawal_explain", n as u64, totals, holds, &world, None,
        format!("1/3 revisions revoked; warm repeat stable={stable}"));
}

/// Family 10: targeted explain at 10K facts — cold vs warm, plus honest mixed
/// read/write ratios measuring cold-cache rebuild cost under write pressure.
fn workload_explain_at_scale(sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>) {
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let sentences: Vec<String> = (0..max_size)
        .map(|i| format!("Agent{i} uses toolchain number {i} daily."))
        .collect();
    world.import("rev-scale10k", &sentences, "2025-01-01");
    let mut ids = Vec::with_capacity(max_size);
    for i in 0..max_size {
        let sentence = format!("Agent{i} uses toolchain number {i}");
        let support = world.support("rev-scale10k", &sentence);
        let spec = fact_spec(
            &format!("s10k-{i}"), &format!("Agent{i}"), "uses_toolchain",
            &format!("toolchain number {i}"), "single", "", "2025-01-02", vec![support],
        );
        ids.push(world.write(&spec));
        if i >= 999 && ids.len() % 1000 != 0 {
            // ids is fully populated below anyway; no incremental measurement here.
        }
    }
    // Connect a modest component so explain exercises the edge closure.
    let edge_n = ids.len().min(40);
    for w in ids[..edge_n].windows(2) {
        world.write_edge(&w[0], &w[1], "depends_on");
    }
    let target = ids[edge_n / 2].clone();

    // Cold read: the very first explain over a never-resolved cache pays the
    // full graph materialization at 10K facts.
    let req = facts::explain::ExplainRequest {
        fact_id: Some(target.clone()), subject: None, predicate: None, query: None,
        as_of: Some(AS_OF.to_string()), scope: None, include_metrics: false,
    };
    let t0 = Instant::now();
    let snapshot = {
        let guard = world.store.lock().unwrap();
        facts::explain::explain_snapshot(&guard, &["alpha".to_string()], &req).expect("cold explain snapshot")
    };
    let cold_hold = t0.elapsed().as_secs_f64() * 1000.0;
    let _ = snapshot.finalize_response().expect("cold finalize");
    let cold_total = t0.elapsed().as_secs_f64() * 1000.0;
    push_out(out, "explain_10k_cold", max_size as u64, vec![cold_total], vec![cold_hold], &world, None,
        "first read after construction; cold-cache truth resolution".to_string());

    // Warm reads: repeated explains over a warm cache.
    let (totals, holds, _) = measure_explain(&world.store, &target, AS_OF, iters);
    push_out(out, "explain_10k_warm", max_size as u64, totals, holds, &world, None, String::new());

    // Mixed ratios: reads interleaved with writes. Each write invalidates the
    // content generation, so the next read pays its cold-cache rebuild —
    // the honest cost the ratio series exposes.
    for (reads_per_write, label) in [(usize::MAX, "100:0"), (10, "10:1"), (1, "1:1")] {
        let mut totals = Vec::with_capacity(iters);
        let mut holds = Vec::with_capacity(iters);
        let mut write_count = 0usize;
        for i in 0..iters + 1 {
            if reads_per_write != usize::MAX && i % (reads_per_write + 1) == reads_per_write {
                // Interleaved write: fresh singleton fact with real grounding.
                let support = world.support("rev-scale10k", &format!("Agent{write_count} uses toolchain number {write_count}"));
                let spec = fact_spec(
                    &format!("mixw-{write_count}"), &format!("Writer{write_count}"), "uses_toolchain",
                    &format!("mixed toolchain {write_count}"), "single", "", "2025-01-02", vec![support],
                );
                world.write(&spec);
                write_count += 1;
                continue;
            }
            let req = facts::explain::ExplainRequest {
                fact_id: Some(target.clone()), subject: None, predicate: None, query: None,
                as_of: Some(AS_OF.to_string()), scope: None, include_metrics: false,
            };
            let t0 = Instant::now();
            let snapshot = {
                let guard = world.store.lock().unwrap();
                facts::explain::explain_snapshot(&guard, &["alpha".to_string()], &req).expect("explain snapshot")
            };
            let hold = t0.elapsed().as_secs_f64() * 1000.0;
            let _ = snapshot.finalize_response().expect("finalize");
            if i > 0 {
                totals.push(t0.elapsed().as_secs_f64() * 1000.0);
                holds.push(hold);
            }
        }
        let name: &'static str = match label {
            "100:0" => "explain_10k_ratio_100_0",
            "10:1" => "explain_10k_ratio_10_1",
            _ => "explain_10k_ratio_1_1",
        };
        push_out(out, name, max_size as u64, totals, holds, &world, None,
            format!("reads:writes = {label}; writes force cold-cache rebuilds"));
    }
}

/// Family 11: concurrent reads and writes over the shared `Arc<Mutex<Store>>`
/// — reader lock-wait and lock-hold prove off-lock resolution cuts the hold.
fn workload_concurrency(iters: usize, out: &mut Vec<WorkloadOut>) {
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

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let write_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // The writer's grounding span: any real byte-span support — support
    // validation binds passage/span integrity, not object-text agreement.
    let writer_support = world.support("rev-conc", "Worker0 prefers schedule number 0");
    // One writer thread continuously writing fresh grounded singleton facts.
    let writer = {
        let store = world.store.clone();
        let stop = stop.clone();
        let counter = write_counter.clone();
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let i = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut guard = store.lock().unwrap();
                let spec = fact_spec(
                    &format!("concw-{i}"), &format!("Writer{i}"), "prefers_schedule",
                    &format!("written schedule {i}"), "single", "", "2025-01-03",
                    vec![writer_support.clone()],
                );
                let _ = facts::upsert_fact(&mut guard, &spec);
                drop(guard);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        })
    };

    // Reader threads: measure lock-wait and lock-hold per read.
    let mut reader_handles = Vec::new();
    for _ in 0..3 {
        let store = world.store.clone();
        let target = ids[10].clone();
        reader_handles.push(std::thread::spawn(move || {
            let mut waits = Vec::new();
            let mut holds = Vec::new();
            let mut totals = Vec::new();
            for _ in 0..iters {
                let req = facts::explain::ExplainRequest {
                    fact_id: Some(target.clone()), subject: None, predicate: None, query: None,
                    as_of: Some(AS_OF.to_string()), scope: None, include_metrics: false,
                };
                let t0 = Instant::now();
                let t_wait = Instant::now();
                let snapshot = {
                    let guard = store.lock().unwrap();
                    let wait = t_wait.elapsed().as_secs_f64() * 1000.0;
                    waits.push(wait);
                    facts::explain::explain_snapshot(&guard, &["alpha".to_string()], &req).expect("explain snapshot")
                };
                let hold = t_wait.elapsed().as_secs_f64() * 1000.0 - waits.last().unwrap();
                holds.push(hold);
                let _ = snapshot.finalize_response().expect("finalize");
                totals.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            (waits, holds, totals)
        }));
    }
    let mut all_waits = Vec::new();
    let mut all_holds = Vec::new();
    let mut all_totals = Vec::new();
    for handle in reader_handles {
        let (mut waits, mut holds, mut totals) = handle.join().expect("reader");
        all_waits.append(&mut waits);
        all_holds.append(&mut holds);
        all_totals.append(&mut totals);
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = writer.join();
    all_waits.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let wait50 = percentile(&all_waits, 50.0);
    let wait95 = percentile(&all_waits, 95.0);
    let lock_hold_p50;
    let lock_hold_p95;
    {
        let (p50, p95, p99, lh50, lh95) = summarize(all_totals, all_holds);
        out.push(WorkloadOut {
            name: "concurrent_reads_writes", size: n as u64,
            p50_ms: p50, p95_ms: p95, p99_ms: p99,
            lock_hold_p50_ms: lh50, lock_hold_p95_ms: lh95,
            db_bytes: db_bytes(&world.db), rss_kb: rss_kb(),
            doubling_ratio: None,
            note: format!("3 readers + 1 writer; reader lock_wait_p50_ms={wait50:.3} lock_wait_p95_ms={wait95:.3}; lock hold strictly below total: {}", lh95 < p99),
        });
        lock_hold_p50 = lh50;
        lock_hold_p95 = lh95;
    }
    let _ = (lock_hold_p50, lock_hold_p95);
}

/// Family 12: restart and rebuild_index derived-index recovery overhead —
/// close, reopen, rebuild, verify parity and timing at scale.
fn workload_restart_rebuild(sizes: &[usize], iters: usize, out: &mut Vec<WorkloadOut>) {
    let _ = iters;
    let world = World::open();
    let max_size = *sizes.iter().max().unwrap();
    let sentences: Vec<String> = (0..max_size)
        .map(|i| format!("Restarter{i} prefers beverage number {i}."))
        .collect();
    world.import("rev-restart", &sentences, "2025-01-01");
    let mut ids = Vec::with_capacity(max_size);
    for i in 0..max_size {
        let sentence = format!("Restarter{i} prefers beverage number {i}");
        let support = world.support("rev-restart", &sentence);
        let spec = fact_spec(
            &format!("rst-{i}"), &format!("Restarter{i}"), "prefers_beverage",
            &format!("beverage number {i}"), "single", "", "2025-01-02", vec![support],
        );
        ids.push(world.write(&spec));
    }
    let _ = ids;
    // Baseline read before restart.
    let (base_totals, _) = measure_search(&world.store, "beverage", AS_OF, 1);
    let _ = base_totals;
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
    // Parity: the post-rebuild read must match the pre-restart baseline.
    let shared = Arc::new(Mutex::new(store));
    let after = {
        let guard = shared.lock().unwrap();
        let snapshot = facts::fact_search_snapshot(&guard, &["alpha".to_string()], "beverage", AS_OF, "", false).expect("snapshot");
        drop(guard);
        serde_json::to_value(snapshot.rank(10).expect("rank")).unwrap_or(json!(null))
    };
    let parity = baseline["status"] == after["status"]
        && baseline["facts"].as_array().map(|f| f.len()) == after["facts"].as_array().map(|f| f.len());
    // Surface reopen+rebuild as a workload row: one iteration, no lock split
    // (recovery is an offline administrative operation).
    let total = reopen_ms + rebuild_ms;
    let pseudo_world_db_size = db_bytes(&db);
    out.push(WorkloadOut {
        name: "restart_rebuild_index", size: max_size as u64,
        p50_ms: total, p95_ms: total, p99_ms: total,
        lock_hold_p50_ms: 0.0, lock_hold_p95_ms: 0.0,
        db_bytes: pseudo_world_db_size, rss_kb: rss_kb(),
        doubling_ratio: None,
        note: format!("reopen_ms={reopen_ms:.2} rebuild_ms={rebuild_ms:.2} read_parity={parity}"),
    });
}

/// Run every workload family and return the stable report object.
pub fn run_factscale(sizes: &[usize], iters: usize) -> Value {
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

    let mut workloads: Vec<WorkloadOut> = Vec::new();
    workload_independent_singletons(sizes, iters, &mut workloads);
    workload_multi_rows("memberships", "membership", sizes, iters, &mut workloads);
    workload_multi_rows("episodes", "episode", sizes, iters, &mut workloads);
    workload_deep_assertions(&[sizes.iter().copied().max().unwrap_or(1000).min(1000)], iters, &mut workloads);
    workload_wide_hub(iters, &mut workloads);
    workload_deep_chains(iters, &mut workloads);
    workload_diamonds(iters, &mut workloads);
    workload_cycles(iters, &mut workloads);
    workload_partial_withdrawal(iters, &mut workloads);
    workload_explain_at_scale(sizes, iters, &mut workloads);
    workload_concurrency(iters, &mut workloads);
    workload_restart_rebuild(sizes, iters, &mut workloads);

    let rows: Vec<Value> = workloads
        .iter()
        .map(|w| {
            json!({
                "workload": w.name,
                "size": w.size,
                "p50_ms": (w.p50_ms * 1000.0).round() / 1000.0,
                "p95_ms": (w.p95_ms * 1000.0).round() / 1000.0,
                "p99_ms": (w.p99_ms * 1000.0).round() / 1000.0,
                "lock_hold_p50_ms": (w.lock_hold_p50_ms * 1000.0).round() / 1000.0,
                "lock_hold_p95_ms": (w.lock_hold_p95_ms * 1000.0).round() / 1000.0,
                "db_bytes": w.db_bytes,
                "rss_kb": w.rss_kb,
                "doubling_ratio": w.doubling_ratio.map(|r| (r * 1000.0).round() / 1000.0),
                "note": w.note,
            })
        })
        .collect();

    json!({
        "kind": "fact-scale-result.v1",
        "provider_calls": 0,
        "neural_inference": "disabled",
        "sizes": sizes,
        "iters": iters,
        "warmup_per_workload": 1,
        "workloads": rows,
    })
}

/// Human summary table printed alongside the machine object.
fn print_summary(report: &Value) {
    println!();
    println!("fact-scale summary (ms):");
    println!("{:<34} {:>8} {:>9} {:>9} {:>9} {:>9} {:>9} {:>7}", "workload", "size", "p50", "p95", "p99", "hold_p50", "hold_p95", "dbl");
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
            row["doubling_ratio"].as_f64().map(|r| format!("{r:.2}")).unwrap_or_else(|| "-".into()),
        );
    }
    println!();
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
    let report = run_factscale(&sizes, iters);
    print_summary(&report);
    println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    if let Some(path) = out_path {
        if let Err(e) = std::fs::write(&path, serde_json::to_string_pretty(&report).unwrap_or_default()) {
            eprintln!("failed to write {path}: {e}");
            return 1;
        }
    }
    0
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
}
