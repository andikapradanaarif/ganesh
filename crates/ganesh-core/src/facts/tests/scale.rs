use super::*;

/// C5: a legacy assertion-free store at scale resolves a search in bounded
/// time with correct results — the per-fact SQL storm (two roundtrips per
/// fact per read) is eliminated by the shared bulk preload.
#[test]
fn legacy_store_at_scale_searches_without_sql_storm() {
    let (_d, mut store) = test_store();
    // 4,000 legacy facts sharing a small set of passages: 40 revisions x
    // 100 facts each, every fact backed by a span in its revision.
    let fact_count = 4000;
    for batch in 0..40 {
        let rev = format!("scale-r{batch}");
        let text = format!("Batch {batch} notes. ").repeat(4);
        imp(&mut store, entry(&rev, "a", "alpha", "2026-01-01"), &text);
        let (pid, ptext) = passage(&store, &rev);
        for i in 0..100 {
            let needle = format!("Batch {batch}");
            let s = support(&pid, &ptext, &needle);
            let f = spec_full(&format!("scale-k{batch}-{i}"), &format!("Entity{batch}_{i}"), "likes",
                &format!("thing{i}"), "multi", "2026-01-01", vec![s]);
            let fact_id = upsert_fact(&mut store, &f).unwrap().fact_id;
            // Strip assertions: legacy pre-M3.6-C durable shape.
            store.conn.execute(
                "DELETE FROM fact_support_groups WHERE assertion_id IN (SELECT assertion_id FROM fact_assertions WHERE fact_id = ?1)",
                params![fact_id]).unwrap();
            store.conn.execute("DELETE FROM fact_assertions WHERE fact_id = ?1", params![fact_id]).unwrap();
        }
    }
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), fact_count);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_assertions"), 0);

    let start = std::time::Instant::now();
    let out = search_facts(&store, &projects(), "Entity0_0 thing0", "2026-01-15", "", false, 10).unwrap();
    let elapsed = start.elapsed();
    assert!(out.facts.iter().any(|h| h.object == "thing0"), "scale search correct: {:?}", out.facts.len());
    // With per-fact SQL the read issues ~8000 roundtrips (2 per fact) and
    // takes tens of seconds in release; the shared preload keeps it in the
    // low seconds even in unoptimized CI environments.
    assert!(elapsed.as_secs() < 20, "legacy scale read bounded, took {elapsed:?}");
}


// ---------- Hardening commit: C6/C7/C8 regression tests ----------


/// Regression 7: assertion-backed scale — 4,000 singleton assertion-backed
/// facts (assertions intact) project in linear time. Timings printed at
/// 500 / 1,000 / 2,000 / 4,000 for the verification report.
#[test]
fn assertion_backed_scale_projection_stays_linear() {
    let (_d, mut store) = test_store();
    let mut timings: Vec<(usize, std::time::Duration)> = Vec::new();
    let mut written = 0usize;
    for batch in 0..40 {
        let rev = format!("asc-r{batch}");
        let text = format!("Batch {batch} notes. ").repeat(4);
        imp(&mut store, entry(&rev, "a", "alpha", "2026-01-01"), &text);
        let (pid, ptext) = passage(&store, &rev);
        for i in 0..100 {
            let s = support(&pid, &ptext, "Batch");
            let f = spec_full(&format!("asc-k{batch}-{i}"), &format!("ScaleEntity{batch}_{i}"), "likes",
                &format!("thing{i}"), "single", "2026-01-01", vec![s]);
            upsert_fact(&mut store, &f).unwrap();
        }
        written += 100;
        if matches!(written, 500 | 1000 | 2000 | 4000) {
            let start = std::time::Instant::now();
            let snap = crate::facts::query::fact_search_snapshot(&store, &projects(), "ScaleEntity0_0 thing0", "2026-01-15", "", false).unwrap();
            drop(snap);
            let elapsed = start.elapsed();
            timings.push((written, elapsed));
        }
    }
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 4000);
    assert!(count(&store, "SELECT COUNT(*) FROM fact_assertions") >= 4000, "assertions intact");
    for (n, t) in &timings {
        println!("assertion-backed projection timing: {n} facts in {t:?}");
    }
    // Correctness: the target fact is found.
    let out = search_facts(&store, &projects(), "ScaleEntity0_0 thing0", "2026-01-15", "", false, 10).unwrap();
    assert!(out.facts.iter().any(|h| h.object == "thing0"), "scale search correct");
    // Linear budget: quadratic growth at 4,000 (8x the facts vs 500) would be
    // ~64x the 500-fact time; linear is ~8x. Allow generous constant factors
    // but reject quadratic blowup outright.
    let t500 = timings[0].1.as_secs_f64();
    let t4000 = timings[3].1.as_secs_f64();
    assert!(t4000 < 20.0, "absolute bound at 4,000 facts, took {t4000}s");
    if t500 > 0.001 {
        assert!(t4000 / t500 < 40.0, "projection must not blow up quadratically: 500={t500}s 4000={t4000}s");
    }
}



/// Deterministic operation-count assertions on the canonical truth pipeline:
/// a full read over 4,000 independent singleton facts loads every row exactly
/// once and recomputes every singleton slot member exactly once, while a
/// targeted explain over the same store touches only the closure rows of its
/// target — never the whole table.
#[test]
fn resolution_counters_prove_bounded_work_at_scale() {
    let (_d, mut store) = test_store();
    let mut target_fact_id = String::new();
    for batch in 0..40 {
        let rev = format!("ctr-r{batch}");
        let text = format!("Batch {batch} notes. ").repeat(4);
        imp(&mut store, entry(&rev, "a", "alpha", "2026-01-01"), &text);
        let (pid, ptext) = passage(&store, &rev);
        for i in 0..100 {
            let s = support(&pid, &ptext, "Batch");
            let f = spec_full(&format!("ctr-k{batch}-{i}"), &format!("CounterEntity{batch}_{i}"), "likes",
                &format!("thing{i}"), "single", "2026-01-01", vec![s]);
            let receipt = upsert_fact(&mut store, &f).unwrap();
            if batch == 0 && i == 0 {
                target_fact_id = receipt.fact_id;
            }
        }
    }
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 4000);
    assert!(count(&store, "SELECT COUNT(*) FROM fact_assertions") >= 4000, "assertions intact");

    // Full-scan resolution: the whole table enters the pipeline exactly once.
    let eligible = crate::store::eligible_revisions(&store, &projects(), "2026-01-15", "").unwrap();
    let as_of_epoch = unix_seconds_from_iso("2026-01-15").unwrap();
    let mut facts = crate::facts::query::load_all_facts(&store).unwrap();
    let snapshot = crate::facts::truth::EdgeSnapshot::load(&store).unwrap();
    let truth = crate::facts::truth::resolve_truth(&store, &mut facts, &eligible, as_of_epoch, "", &snapshot).unwrap();
    assert_eq!(truth.counters.facts_loaded, 4000, "every independent row enters resolution exactly once");
    assert_eq!(truth.counters.slot_members_processed, 4000, "every singleton slot member recomputed exactly once");
    assert!(truth.counters.edges_loaded <= 1, "one unified edge scan per read, got {}", truth.counters.edges_loaded);
    assert_eq!(truth.completeness, crate::facts::truth::ResolutionCompleteness::Complete);

    // Targeted explain over the same store: closure-bounded, never a scan.
    let req = crate::facts::explain::ExplainRequest {
        fact_id: Some(target_fact_id.clone()),
        subject: None,
        predicate: None,
        query: None,
        as_of: Some("2026-01-15".into()),
        scope: None,
    };
    let (response, counters, completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
    assert_eq!(response.status, "ok");
    assert!(counters.facts_loaded <= 5, "targeted explain is closure-bounded, loaded {}", counters.facts_loaded);
    assert!(counters.edges_loaded <= 1, "one unified edge scan per explain, got {}", counters.edges_loaded);
    assert_eq!(completeness, crate::facts::truth::ResolutionCompleteness::Complete, "independent facts resolve completely");
}

/// Completeness observability (a): an acyclic `depends_on` chain deeper than
/// MAX_EDGE_DEPTH truncates the explain closure exactly at the depth cap and
/// surfaces `ResolutionCompleteness::DepthExceeded` end-to-end.
#[test]
fn over_depth_chain_reports_depth_exceeded() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("depth-r1", "a", "alpha", "2026-01-01"), "Depth chain notes.");
    let (pid, ptext) = passage(&store, "depth-r1");
    let mut ids = Vec::new();
    for i in 0..12 {
        let sp = support(&pid, &ptext, "Depth");
        let f = spec_full(&format!("dep-k{i}"), &format!("DepthEntity{i}"), "allows",
            &format!("mode{i}"), "multi", "2026-01-01", vec![sp]);
        ids.push(upsert_fact(&mut store, &f).unwrap().fact_id);
    }
    // Acyclic depends_on chain F0 -> F1 -> ... -> F11 (12 nodes, 11 hops —
    // strictly deeper than the MAX_EDGE_DEPTH condensed-hop cap of 8).
    for w in ids.windows(2) {
        edge(&mut store, &w[0], &w[1], "depends_on");
    }
    let req = crate::facts::explain::ExplainRequest {
        fact_id: Some(ids[0].clone()),
        subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: None,
    };
    let (_response, _counters, completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
    assert_eq!(completeness, crate::facts::truth::ResolutionCompleteness::DepthExceeded,
        "over-depth chain truncates observably");
}

/// Completeness observability (b): a hub wider than the frontier breadth cap
/// truncates the explain closure and surfaces `BreadthExceeded` end-to-end.
#[test]
fn wide_hub_reports_breadth_exceeded() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("breadth-r1", "a", "alpha", "2026-01-01"), "Breadth hub notes.");
    let (pid, ptext) = passage(&store, "breadth-r1");
    let sp = support(&pid, &ptext, "Breadth");
    let hubf = spec_full("hub-k", "HubEntity", "plans", "expand", "multi", "2026-01-01", vec![sp.clone()]);
    let hub = upsert_fact(&mut store, &hubf).unwrap().fact_id;
    // 300 independent premises in distinct slots: the expansion frontier
    // pushes discovery past the breadth cap in one round.
    for i in 0..300 {
        let sp = support(&pid, &ptext, "Breadth");
        let f = spec_full(&format!("hub-p{i}"), &format!("HubPremise{i}"), "exists",
            &format!("p{i}"), "multi", "2026-01-01", vec![sp]);
        let premise = upsert_fact(&mut store, &f).unwrap().fact_id;
        edge(&mut store, &hub, &premise, "depends_on");
    }
    let req = crate::facts::explain::ExplainRequest {
        fact_id: Some(hub.clone()),
        subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: None,
    };
    let (_response, _counters, completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
    assert_eq!(completeness, crate::facts::truth::ResolutionCompleteness::BreadthExceeded,
        "wide hub truncates observably");
}

/// Completeness observability (c): the mixed depends_on+corrects oscillation
/// — correction suppresses the premise, killing the corrector, inerting the
/// correction — halts the fixpoint and surfaces `NonConvergent` end-to-end,
/// while both nodes degrade fail-closed exactly as before.
#[test]
fn oscillating_correction_reports_non_convergent() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("osc-r1", "a", "alpha", "2026-01-01"), "Oscillation notes.");
    let (pid, ptext) = passage(&store, "osc-r1");
    let sp = support(&pid, &ptext, "Oscillation");
    let tf = spec_full("osc-t", "OscT", "allows", "remote", "multi", "2026-01-01", vec![sp.clone()]);
    let t = upsert_fact(&mut store, &tf).unwrap().fact_id;
    let cf = spec_full("osc-c", "OscC", "allows", "office", "multi", "2026-01-01", vec![sp]);
    let c = upsert_fact(&mut store, &cf).unwrap().fact_id;
    edge(&mut store, &c, &t, "depends_on");
    edge(&mut store, &c, &t, "corrects");
    let req = crate::facts::explain::ExplainRequest {
        fact_id: Some(c.clone()),
        subject: None, predicate: None, query: None,
        as_of: Some("2026-02-01".into()), scope: None,
    };
    let (response, _counters, completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
    assert_eq!(completeness, crate::facts::truth::ResolutionCompleteness::NonConvergent,
        "oscillation halts observably");
    assert_eq!(response.status, "ok", "oscillating node stays explainable");
    // Merge precedence sanity: NonConvergent dominates every other verdict.
    use crate::facts::truth::ResolutionCompleteness as RC;
    assert_eq!(RC::NonConvergent.merge(RC::BreadthExceeded), RC::NonConvergent);
    assert_eq!(RC::BreadthExceeded.merge(RC::DepthExceeded), RC::BreadthExceeded);
    assert_eq!(RC::DepthExceeded.merge(RC::Complete), RC::DepthExceeded);
    assert_eq!(RC::Complete.merge(RC::Complete), RC::Complete);
}
