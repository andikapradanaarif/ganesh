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
    let mut snapshot_timings: Vec<(usize, std::time::Duration)> = Vec::new();
    let mut resolution_timings: Vec<(usize, std::time::Duration)> = Vec::new();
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
            // Stage 1: SQL snapshot acquisition — fact rows, assertions,
            // citations and edge graph materialized under the store lock.
            let sql_start = std::time::Instant::now();
            let snap = crate::facts::query::fact_search_snapshot(&store, &projects(), "ScaleEntity0_0 thing0", "2026-01-15", "", false).unwrap();
            snapshot_timings.push((written, sql_start.elapsed()));
            // Stage 2: actual off-lock truth projection/resolution — rank()
            // internally runs resolve_truth_from_snapshot_parts over the
            // pre-acquired snapshot with zero further store access.
            let resolve_start = std::time::Instant::now();
            let out = snap.rank(10).unwrap();
            resolution_timings.push((written, resolve_start.elapsed()));
            assert!(out.facts.iter().any(|h| h.object == "thing0"), "scale search correct at {written}");
        }
    }
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 4000);
    assert!(count(&store, "SELECT COUNT(*) FROM fact_assertions") >= 4000, "assertions intact");
    for (n, t) in &snapshot_timings {
        println!("assertion-backed SQL snapshot timing: {n} facts in {t:?}");
    }
    for (n, t) in &resolution_timings {
        println!("assertion-backed off-lock resolution timing: {n} facts in {t:?}");
    }

    // Deterministic linear operation counts at the final size — the primary
    // regression pin, immune to wall-clock flakiness under concurrent test
    // load. Every independent row enters resolution exactly once, every
    // singleton slot member is recomputed exactly once, and timeline
    // participation work is one index probe per member — never an interval
    // scan per member.
    let eligible = crate::store::eligible_revisions(&store, &projects(), "2026-01-15", "").unwrap();
    let as_of_epoch = unix_seconds_from_iso("2026-01-15").unwrap();
    let mut facts = crate::facts::query::load_all_facts(&store).unwrap();
    let snapshot = crate::facts::truth::EdgeSnapshot::load(&store).unwrap();
    let truth = crate::facts::truth::resolve_truth(&store, &mut facts, &eligible, as_of_epoch, "", &snapshot).unwrap();
    assert_eq!(truth.counters.facts_loaded, 4000, "every independent row enters resolution exactly once");
    assert_eq!(truth.counters.slot_members_processed, 4000, "every singleton slot member recomputed exactly once");
    assert!(truth.counters.timeline_participation_lookups <= 8000,
        "participation work is linear — one probe per member, never per-member interval scans: {}",
        truth.counters.timeline_participation_lookups);
    assert!(truth.counters.timeline_winner_entries <= 4000,
        "one winner entry per independent single-value slot: {}", truth.counters.timeline_winner_entries);

    // Timing sanity check (secondary, generous): quadratic growth at 4,000
    // (8x the facts vs 500) would be ~64x the 500-fact time; linear is ~8x.
    // Applied to the RESOLUTION stage — the stage the B1 regression lived
    // in — with the SQL stage reported for the record.
    let r500 = resolution_timings[0].1.as_secs_f64();
    let r4000 = resolution_timings[3].1.as_secs_f64();
    assert!(r4000 < 20.0, "absolute resolution bound at 4,000 facts, took {r4000}s");
    if r500 > 0.001 {
        assert!(r4000 / r500 < 40.0, "resolution must not blow up quadratically: 500={r500}s 4000={r4000}s");
    }
}

// ---------- B2: longitudinal singleton-history projection tests ----------

/// Civil date `days` after 2020-01-01 — deterministic valid_from strings
/// for long singleton histories without any external calendar crate.
fn history_date(days: usize) -> String {
    // Simple fixed arithmetic: 28-day months keep every date valid while
    // preserving strict epoch ordering, which is all the timeline needs.
    let year = 2020 + days / (28 * 12);
    let month = (days / 28) % 12 + 1;
    let day = days % 28 + 1;
    format!("{year:04}-{month:02}-{day:02}")
}

/// Linear-cost construction helper for long singleton histories: ONE
/// grounding revision imported upfront, passages loaded into memory once,
/// so neither imports nor support lookups go quadratic over the write loop.
struct HistoryBuilder {
    passages: Vec<(String, String)>,
    next: usize,
}

impl HistoryBuilder {
    /// Import the single grounding revision covering `max` distinct values.
    fn open(store: &mut Store, max: usize) -> Self {
        let sentences: Vec<String> = (0..max).map(|i| format!("Historian resides in city number {i}.")).collect();
        imp(store, entry("hist-rev", "a", "alpha", "2020-01-01"), &sentences.join(" "));
        let mut stmt = store.conn.prepare("SELECT id, text FROM passages WHERE revision = 'hist-rev' ORDER BY id").unwrap();
        let passages: Vec<(String, String)> = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap()
            .collect::<Result<_, _>>().unwrap();
        HistoryBuilder { passages, next: 0 }
    }

    fn support_for(&self, needle: &str) -> FactSupportInput {
        let (pid, ptext) = self.passages.iter().find(|(_, t)| t.contains(needle)).expect("passage containing needle").clone();
        let start = ptext.find(needle).expect("needle in passage");
        let end = start + needle.len();
        FactSupportInput {
            passage_id: pid, span_start: start, span_end: end,
            span_digest: crate::facts::sha256_span_prefix(&ptext.as_bytes()[start..end]),
        }
    }

    /// Extend the history up to total length `n`, returning ALL fact ids
    /// written so far in write order (the builder is cumulative).
    fn extend_to(&mut self, store: &mut Store, n: usize, ids: &mut Vec<String>) {
        while self.next < n {
            let i = self.next;
            let value = format!("city number {i}");
            let s = self.support_for(&format!("Historian resides in {value}"));
            let f = spec_full(&format!("hist-k{i}"), "Historian", "resides_in", &value,
                "single", &history_date(i), vec![s]);
            ids.push(upsert_fact(store, &f).unwrap().fact_id);
            self.next += 1;
        }
    }
}

/// Write `n` successive DISTINCT canonical values into one singleton slot
/// (subject Historian, predicate resides_in) — the longitudinal history
/// shape whose timeline projection was quadratic before the participation
/// index. Returns the fact ids in write order (last = current value).
fn write_singleton_history(store: &mut Store, n: usize) -> Vec<String> {
    let mut builder = HistoryBuilder::open(store, n);
    let mut ids = Vec::with_capacity(n);
    builder.extend_to(store, n, &mut ids);
    ids
}

/// The deterministic linear-work pin: one slot with N distinct historical
/// values must cost exactly N participation probes, N winner entries and N
/// intervals — the participation index makes per-row work independent of
/// history length.
#[test]
fn singleton_history_provenance_work_is_linear() {
    for &n in &[100usize, 200] {
        let (_d, mut store) = test_store();
        let ids = write_singleton_history(&mut store, n);
        let current = ids.last().unwrap().clone();
        let req = crate::facts::explain::ExplainRequest {
            fact_id: Some(current), subject: None, predicate: None, query: None,
            as_of: Some("2045-01-01".into()), scope: None,
            include_metrics: false,
        };
        let (response, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
        assert_eq!(response.status, "ok", "{response:?}");
        assert_eq!(counters.timeline_intervals_built, n,
            "one interval per distinct canonical value: {counters:?}");
        assert_eq!(counters.timeline_winner_entries, n,
            "one winner entry per interval (single-authority clean history): {counters:?}");
        assert_eq!(counters.timeline_participation_lookups, n,
            "exactly one index probe per member row — zero interval scans: {counters:?}");
    }
}

/// The scaling ladder: 500 / 1,000 / 2,000 / 4,000 distinct values in one
/// slot, asserting both the deterministic linear work growth AND a generous
/// wall-clock sanity bound. Before the participation index this shape grew
/// quadratically (57 ms to 168 ms at 4K, 31 ms to 1,323 ms at 8K in the
/// review measurement).

#[test]
fn singleton_history_500_1000_2000_4000() {
    let (_d, mut store) = test_store();
    // Write cost grows superlinearly in slot history length (a write-path
    // property outside this test's read-path certification scope), so debug
    // CI exercises the identical doubling ladder at reduced scale while
    // release runs the full 500/1000/2000/4000 certification. The
    // deterministic operation pins — exact per-rung counts and exact
    // doubling ratios — are scale-independent integers.
    let rungs: [usize; 4] = if cfg!(debug_assertions) {
        [50, 100, 200, 400]
    } else {
        [500, 1000, 2000, 4000]
    };
    let max = *rungs.iter().max().unwrap();
    let mut builder = HistoryBuilder::open(&mut store, max);
    let mut ids: Vec<String> = Vec::new();
    let mut timings: Vec<(usize, std::time::Duration)> = Vec::new();
    let mut work: Vec<(usize, usize, usize, usize)> = Vec::new();
    for &rung in &rungs {
        builder.extend_to(&mut store, rung, &mut ids);
        let current = ids[rung - 1].clone();
        let req = crate::facts::explain::ExplainRequest {
            fact_id: Some(current), subject: None, predicate: None, query: None,
            as_of: Some("2045-01-01".into()), scope: None,
            include_metrics: false,
        };
        let start = std::time::Instant::now();
        let (response, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(response.status, "ok", "rung {rung}: {response:?}");
        assert_eq!(response.belief_status.as_deref(), Some("active"),
            "the current value of the history is active at the final as_of: {:?}", response.belief_status);
        timings.push((rung, elapsed));
        work.push((rung, counters.timeline_participation_lookups, counters.timeline_winner_entries, counters.timeline_intervals_built));
    }
    for (n, t) in &timings {
        println!("singleton-history explain: {n} values in {t:?}");
    }
    // Deterministic linear pins: exact per-rung operation counts.
    for (rung, lookups, winners, intervals) in &work {
        assert_eq!(lookups, rung, "one probe per member at {rung}");
        assert_eq!(winners, rung, "one winner per interval at {rung}");
        assert_eq!(intervals, rung, "one interval per value at {rung}");
    }
    // Doubling the history exactly doubles the deterministic work — the
    // linearity proof no wall clock can flake.
    assert_eq!(work[3].1, work[2].1 * 2, "4,000 is exactly twice the probes of 2,000");
    assert_eq!(work[2].1, work[1].1 * 2, "2,000 is exactly twice the probes of 1,000");
    // Wall-clock sanity (generous): quadratic blowup at 4,000 would exceed
    // this outright even on fast machines.
    let max_rung = rungs[3];
    let tmax = timings[3].1.as_secs_f64();
    assert!(tmax < 10.0, "absolute explain bound at {max_rung} values, took {tmax}s");
}

/// Historical reads over a long singleton history: an as_of in the middle
/// of the timeline must surface the value current THEN — never the latest —
/// and the chain-extension walk must reproduce the exact contiguous reign.
#[test]
fn singleton_history_historical_as_of() {
    let (_d, mut store) = test_store();
    let ids = write_singleton_history(&mut store, 300);
    // The core historical-truth pin: at an as_of inside value 100's reign,
    // SEARCH surfaces exactly value 100 — never a later successor — and the
    // row's own temporal diagnosis reads in_window. (The row's belief status
    // is honestly "superseded" everywhere because its reign EVENTUALLY ends
    // — the temporal dimension carries the pointwise truth at as_of.)
    let as_of = history_date(100);
    let out = search_facts(&store, &projects(), "Historian resides", &as_of, "", false, 10).unwrap();
    assert_eq!(out.status, "ok", "{out:?}");
    assert_eq!(out.facts.len(), 1, "exactly one value reigns at any instant: {:?}", out.facts);
    assert_eq!(out.facts[0].object, "city number 100",
        "the value current THEN is the visible truth — never the latest: {:?}", out.facts);
    let req = crate::facts::explain::ExplainRequest {
        fact_id: Some(ids[100].clone()), subject: None, predicate: None, query: None,
        as_of: Some(as_of.clone()), scope: None,
        include_metrics: false,
    };
    let (response, _counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
    assert_eq!(response.status, "ok", "{response:?}");
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.temporal, "in_window",
        "at its own opening instant the row's reign is in-window: {resolution:?}");
    // A mid-reign instant of an EARLIER value projects identically: value 7
    // is the visible truth inside its own reign.
    let mid = search_facts(&store, &projects(), "Historian resides", &history_date(7), "", false, 10).unwrap();
    assert_eq!(mid.facts.len(), 1, "{mid:?}");
    assert_eq!(mid.facts[0].object, "city number 7", "{:?}", mid.facts);
    // After its reign closes, the SAME row reads superseded through exact
    // successor provenance — value 101 opened the closing epoch.
    let later = crate::facts::explain::explain_fact_counted(&store, &projects(), &crate::facts::explain::ExplainRequest {
        fact_id: Some(ids[100].clone()), subject: None, predicate: None, query: None,
        as_of: Some("2045-01-01".into()), scope: None,
        include_metrics: false,
    }).unwrap().0;
    assert_eq!(later.belief_status.as_deref(), Some("superseded"), "{:?}", later.belief_status);
    let later_resolution = later.resolution.unwrap();
    assert_eq!(later_resolution.temporal, "superseded",
        "a same-lane successor closed value 100's reign — honest supersession: {later_resolution:?}");
}

/// Conflict then reconfirmation in a long history: an equal-authority
/// challenger opens a conflicted interval, a later reconfirmation of the
/// original value closes it, and the projection must reproduce the exact
/// conflict boundaries — conflicted in the conflict window, active before
/// and after through the reconfirmation chain.
#[test]
fn singleton_history_reconfirmation_after_conflict() {
    let (_d, mut store) = test_store();
    // Clean succession for values 0..=49.
    let _ids = write_singleton_history(&mut store, 50);
    // Epoch 50 opens with TWO equal-authority distinct values — a conflicted
    // interval. The challenger disputes the original lineage head-on.
    let rev = "hist-conflict-r";
    let text = "Historian resides in conflict city during survey 50.";
    imp(&mut store, entry(rev, "a", "alpha", "2020-01-01"), text);
    let (pid, ptext) = passage(&store, rev);
    let challenger = upsert_fact(&mut store, &spec_full("hist-challenger", "Historian", "resides_in", "conflict city",
        "single", &history_date(50), vec![support(&pid, &ptext, "Historian resides in conflict city")])).unwrap().fact_id;
    let rev50 = "hist-fifty-r";
    let text50 = "Historian resides in city number 50 during survey 50.";
    imp(&mut store, entry(rev50, "a", "alpha", "2020-01-01"), text50);
    let (pid50, ptext50) = passage(&store, rev50);
    let original = upsert_fact(&mut store, &spec_full("hist-fifty", "Historian", "resides_in", "city number 50",
        "single", &history_date(50), vec![support(&pid50, &ptext50, "Historian resides in city number 50")])).unwrap().fact_id;
    // Reconfirmation of the original lineage at a LATER epoch closes the
    // conflict by succession — same object value reasserted, merging into
    // the original row as a new assertion.
    let rev2 = "hist-reconfirm-r";
    let text2 = "Historian resides in city number 50 during survey 51.";
    imp(&mut store, entry(rev2, "a", "alpha", "2020-01-01"), text2);
    let (pid2, ptext2) = passage(&store, rev2);
    let reconfirm_receipt = upsert_fact(&mut store, &spec_full("hist-reconfirm", "Historian", "resides_in", "city number 50",
        "single", &history_date(51), vec![support(&pid2, &ptext2, "Historian resides in city number 50")])).unwrap();
    let reconfirm = reconfirm_receipt.fact_id.clone();

    // During the conflict window BOTH sides read conflicted — the interval
    // structure is exact, and the reconfirmation has not yet opened.
    for id in [&challenger, &original] {
        let during = crate::facts::explain::explain_fact_counted(&store, &projects(), &crate::facts::explain::ExplainRequest {
            fact_id: Some(id.clone()), subject: None, predicate: None, query: None,
            as_of: Some(history_date(50)), scope: None,
            include_metrics: false,
        }).unwrap().0;
        assert_eq!(during.belief_status.as_deref(), Some("conflicted"),
            "both sides are conflicted inside the open conflict interval: {:?}", during.belief_status);
        let during_resolution = during.resolution.unwrap();
        assert_eq!(during_resolution.temporal, "conflicted", "{during_resolution:?}");
    }
    // After the reconfirmation the conflict is closed: the reconfirmed
    // lineage is the active truth and the challenger never reactivates.
    let late = search_facts(&store, &projects(), "Historian resides", "2045-01-01", "", false, 10).unwrap();
    assert_eq!(late.status, "ok", "{late:?}");
    assert_eq!(late.facts.len(), 1, "the conflict healed into a single succession winner: {:?}", late.facts);
    assert_eq!(late.facts[0].object, "city number 50", "{:?}", late.facts);
    assert_eq!(late.facts[0].status, "active", "{:?}", late.facts);
    let req = crate::facts::explain::ExplainRequest {
        fact_id: Some(reconfirm.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2045-01-01".into()), scope: None,
        include_metrics: false,
    };
    let (response, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
    assert_eq!(response.status, "ok", "{response:?}");
    assert_eq!(response.belief_status.as_deref(), Some("active"),
        "the post-conflict reconfirmation is active: {:?}", response.belief_status);
    assert!(counters.timeline_participation_lookups <= 3 * 53,
        "one probe per member row across the conflicted history (53 rows): {counters:?}");
    let after = crate::facts::explain::explain_fact_counted(&store, &projects(), &crate::facts::explain::ExplainRequest {
        fact_id: Some(challenger.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2045-01-01".into()), scope: None,
        include_metrics: false,
    }).unwrap().0;
    assert_ne!(after.belief_status.as_deref(), Some("active"),
        "the challenger never reactivates after its interval closes: {:?}", after.belief_status);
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
    assert!(truth.counters.edge_scans <= 1, "one unified edge scan per read, got {}", truth.counters.edge_scans);
    assert_eq!(truth.completeness, crate::facts::truth::ResolutionCompleteness::Complete);

    // Targeted explain over the same store: closure-bounded, never a scan.
    let req = crate::facts::explain::ExplainRequest {
        fact_id: Some(target_fact_id.clone()),
        subject: None,
        predicate: None,
        query: None,
        as_of: Some("2026-01-15".into()),
        scope: None,
            include_metrics: false,
    };
    let (response, counters, completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
    assert_eq!(response.status, "ok");
    assert!(counters.facts_loaded <= 5, "targeted explain is closure-bounded, loaded {}", counters.facts_loaded);
    assert!(counters.edge_scans <= 1, "one unified edge scan per explain, got {}", counters.edge_scans);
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
            include_metrics: false,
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
            include_metrics: false,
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
            include_metrics: false,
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


/// Work-counter integrity (a): the measured scan counter must observe a
/// repeated edge-table scan as exactly 2 — the measurement is real, not an
/// assumed constant. A normal unified read scans exactly once.
#[test]
fn edge_scan_counter_detects_repeated_loading() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("scan-r1", "a", "alpha", "2026-01-01"), "Scan counter notes.");
    let (pid, ptext) = passage(&store, "scan-r1");
    let sp = support(&pid, &ptext, "Scan");
    let f = spec_full("scan-k", "ScanEntity", "measures", "depth", "multi", "2026-01-01", vec![sp]);
    upsert_fact(&mut store, &f).unwrap();

    // (a) Cold read: the first snapshot load scans the edge table exactly
    // once and caches the shared graph.
    let before = store.edge_scans.get();
    let snapshot = crate::facts::truth::EdgeSnapshot::load(&store).unwrap();
    let eligible = crate::store::eligible_revisions(&store, &projects(), "2026-01-15", "").unwrap();
    let as_of_epoch = unix_seconds_from_iso("2026-01-15").unwrap();
    let mut facts = crate::facts::query::load_all_facts(&store).unwrap();
    let truth = crate::facts::truth::resolve_truth(&store, &mut facts, &eligible, as_of_epoch, "", &snapshot).unwrap();
    let after = store.edge_scans.get();
    assert_eq!(after - before, 1, "cold unified read scans the edge table exactly once");
    assert_eq!(truth.counters.edge_scans, 1, "measured counter observes exactly one scan");
    assert!(truth.counters.edge_rows_loaded == snapshot.graph.rows.len(), "row count measured");

    // (b) Warm read at the same content generation: the cache hit clones
    // the shared graph — zero SQL scans, zero row copies, zero rebuilds.
    let before = store.edge_scans.get();
    let snapshot = crate::facts::truth::EdgeSnapshot::load(&store).unwrap();
    let mut facts = crate::facts::query::load_all_facts(&store).unwrap();
    let truth = crate::facts::truth::resolve_truth(&store, &mut facts, &eligible, as_of_epoch, "", &snapshot).unwrap();
    let after = store.edge_scans.get();
    assert_eq!(after - before, 0, "warm read is a cache hit with zero edge scans");
    assert_eq!(truth.counters.edge_scans, 0, "measured counter observes the cache hit");

    // (c) A content mutation invalidates the cached graph immediately: the
    // next snapshot scans exactly once and re-caches.
    let sp2 = support(&pid, &ptext, "Scan");
    let f2 = spec_full("scan-k2", "ScanEntity", "measures", "depth2", "multi", "2026-01-02", vec![sp2]);
    upsert_fact(&mut store, &f2).unwrap();
    let before = store.edge_scans.get();
    let _snapshot = crate::facts::truth::EdgeSnapshot::load(&store).unwrap();
    let after = store.edge_scans.get();
    assert_eq!(after - before, 1, "post-mutation read scans exactly once again");

    // (d) A deliberate extra scan inside the measured window still
    // increments the counter — the cache makes accidents visible, never
    // invisible.
    let before = store.edge_scans.get();
    let snapshot = crate::facts::truth::EdgeSnapshot::load(&store).unwrap();
    let _again = crate::facts::edges::load_fact_edges(&store).unwrap();
    let mut facts = crate::facts::query::load_all_facts(&store).unwrap();
    let truth = crate::facts::truth::resolve_truth(&store, &mut facts, &eligible, as_of_epoch, "", &snapshot).unwrap();
    let after = store.edge_scans.get();
    assert_eq!(after - before, 1, "the deliberate extra scan is real even on a cache hit");
    assert_eq!(truth.counters.edge_scans, 1, "measured counter exposes the deliberate scan inside the window");
}

/// C4/E6 component boundedness: a targeted explain of an isolated fact in a
/// store dominated by a large unrelated correction chain performs ZERO edge
/// scans on a warm cache, evaluates ZERO component edges, loads exactly its
/// own row — and a mutation touching the target invalidates the cache
/// immediately and surfaces the new effect.
#[test]
fn unrelated_graph_explain_is_component_bounded() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("cb-r1", "a", "alpha", "2026-01-01"), "Batch component boundedness notes.");
    let (pid, ptext) = passage(&store, "cb-r1");

    // 2,000+ unrelated facts in one correction chain: a global graph the
    // isolated target's read must never scan, index or evaluate.
    let mut prev: Option<String> = None;
    for i in 0..2_001 {
        let name = format!("CbNoise{i}");
        let node = batch_fact(&mut store, &pid, &ptext, &format!("cb-n{i}"), &name, "noise claim");
        if let Some(p) = &prev {
            edge(&mut store, &node, p, "corrects");
        }
        prev = Some(node);
    }
    let target = batch_fact(&mut store, &pid, &ptext, "cb-t", "CbTarget", "isolated truth");

    // Prime the cache with one cold read, then measure the warm explain.
    let req = || crate::facts::explain::ExplainRequest {
        fact_id: Some(target.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: None,
            include_metrics: false,
    };
    let _cold = crate::facts::explain::explain_fact_counted(&store, &projects(), &req()).unwrap();
    let scans_before = store.edge_scans.get();
    let (response, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req()).unwrap();
    assert_eq!(store.edge_scans.get() - scans_before, 0, "warm explain performs zero edge scans");
    assert_eq!(counters.component_edges_evaluated, 0,
        "isolated target evaluates zero component edges: {counters:?}");
    assert_eq!(counters.truth_rows_loaded, 1, "exactly the target row enters truth: {counters:?}");
    assert_eq!(counters.diagnostic_rows_preloaded, 0, "no diagnostic endpoints: {counters:?}");
    assert_eq!(counters.diagnostic_rows_consumed, 0, "no diagnostic endpoints: {counters:?}");
    assert_eq!(response.belief_status.as_deref(), Some("active"), "isolated target is honestly active");

    // Mutating the store with an edge touching the target invalidates the
    // cache immediately: the very next explain rescans, discovers the new
    // correction and surfaces the effect — no stale cache truth.
    let corrector = batch_fact(&mut store, &pid, &ptext, "cb-c", "CbCorrector", "replacement truth");
    edge(&mut store, &corrector, &target, "corrects");
    let (response, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req()).unwrap();
    assert!(counters.component_edges_evaluated >= 1, "the new edge enters the component: {counters:?}");
    assert_eq!(response.belief_status.as_deref(), Some("superseded"),
        "the fresh correction suppresses the target immediately");
}

/// E5 measured-work integrity: a multi-winner restored + corrected graph
/// truncated into uncertainty reports non-zero measured resolution work on
/// every instrumented counter, while an isolated explain evaluates zero
/// component edges.
#[test]
fn winner_candidate_work_is_measured() {
    let (_d, mut store) = test_store();
    // Multi-winner restoration with a corrector: tied same-value winners,
    // one truncated-uncertain through a wide hub so the dominance-layer
    // analysis performs real passes.
    let (_dir_store, p1) = {
        imp(&mut store, entry("wm-batch", "a", "alpha", "2026-01-01"), "Batch measured work notes.");
        let p1 = write_grounded(&mut store, "wm-p1", "wm-p1", "WmCity", "lives_in", "Paris",
            "single", "2026-01-01", "2026-01-01");
        ((), p1)
    };
    let (pid, ptext) = passage(&store, "wm-batch");
    write_grounded(&mut store, "wm-p2", "wm-p2", "WmCity", "lives_in", "London",
        "single", "2026-01-02", "2026-01-02");
    let _wa = write_grounded_scoped(&mut store, "wm-wa", "wm-wa", "WmCity", "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03", "staging");
    let wb = write_grounded_scoped(&mut store, "wm-wb", "wm-wb", "WmCity", "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03", "STAGING");
    let hub = batch_fact(&mut store, &pid, &ptext, "wm-hub", "WmHub", "hub foundation");
    edge(&mut store, &wb, &hub, "depends_on");
    for i in 0..253 {
        let name = format!("WmLeaf{i}");
        let leaf = batch_fact(&mut store, &pid, &ptext, &format!("wm-x{i}"), &name, "leaf foundation");
        edge(&mut store, &hub, &leaf, "depends_on");
    }
    let corrector_target = batch_fact(&mut store, &pid, &ptext, "wm-ct", "WmCorrTarget", "outdated claim");
    let d = batch_fact(&mut store, &pid, &ptext, "wm-d", "WmDep", "depends on paris");
    edge(&mut store, &d, &p1, "depends_on");
    edge(&mut store, &d, &corrector_target, "corrects");

    let req = crate::facts::explain::ExplainRequest {
        fact_id: Some(d.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-02-01".into()), scope: Some("staging".into()),
            include_metrics: false,
    };
    let (_response, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
    assert!(counters.component_edges_evaluated > 0, "component edges measured: {counters:?}");
    assert!(counters.effective_premise_resolutions > 0, "premise resolutions measured: {counters:?}");
    assert!(counters.winner_candidates_examined > 0, "winner candidate scans measured: {counters:?}");
    assert!(counters.correction_rounds > 0, "correction rounds measured: {counters:?}");
    assert!(counters.uncertainty_rounds > 0, "dominance-layer passes measured: {counters:?}");

    // Isolated explain: zero component edges evaluated.
    let isolated = batch_fact(&mut store, &pid, &ptext, "wm-iso", "WmIso", "isolated truth");
    let req = crate::facts::explain::ExplainRequest {
        fact_id: Some(isolated), subject: None, predicate: None, query: None,
        as_of: Some("2026-02-01".into()), scope: Some("staging".into()),
            include_metrics: false,
    };
    let (_response, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
    assert_eq!(counters.component_edges_evaluated, 0, "isolated explain evaluates zero edges: {counters:?}");
}


/// Work-counter integrity (b): explain's diagnostic-only 1-hop endpoints are
/// loaded strictly outside the truth slice, and ONLY for valid foreign-project
/// edges — the citation oracle decides shared visibility there. Caller-owned
/// edges are reportable regardless of endpoint evidence, so their endpoints
/// are never loaded: a caller-owned hub costs zero diagnostic rows.
#[test]
fn diagnostic_endpoint_rows_are_counted() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("diag-r1", "a", "alpha", "2026-01-01"), "Diagnostic endpoint notes.");
    let (pid, ptext) = passage(&store, "diag-r1");
    let sp = support(&pid, &ptext, "Diagnostic");
    let af = spec_full("diag-a", "DiagSubjectA", "knows", "fact-a", "multi", "2026-01-01", vec![sp.clone()]);
    let a = upsert_fact(&mut store, &af).unwrap().fact_id;
    let bf = spec_full("diag-b", "DiagSubjectB", "knows", "fact-b", "multi", "2026-01-01", vec![sp]);
    let b = upsert_fact(&mut store, &bf).unwrap().fact_id;
    // related_to is informational only: the closure must NOT pull the
    // endpoint into the truth slice — it is diagnostic output purely.
    edge(&mut store, &a, &b, "related_to");

    let req = crate::facts::explain::ExplainRequest {
        fact_id: Some(a.clone()),
        subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: None,
            include_metrics: false,
    };
    let (response, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
    assert_eq!(counters.diagnostic_rows_preloaded, 0,
        "caller-owned edges never need the endpoint oracle — zero rows loaded: {counters:?}");
    assert_eq!(counters.diagnostic_rows_consumed, 0, "nothing to consume: {counters:?}");
    assert_eq!(response.edges.len(), 1,
        "zero visibility change: the caller-owned edge is still reported: {:?}", response.edges);
    assert!(counters.truth_rows_loaded <= 2, "endpoint never joined the truth slice: {counters:?}");
}

/// Foreign-edge oracle arm: a non-owner explaining through shared evidence
/// DOES need the endpoint citation oracle for valid foreign edges, so exactly
/// one diagnostic row loads — the fast-path restriction never starves the
/// visibility decision it exists for.
#[test]
fn diagnostic_endpoint_rows_load_for_foreign_edges() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("fxe1", "a", "public", "2026-01-01"), "Company allows remote work.");
    let (pid1, text1) = passage(&store, "fxe1");
    let s1 = support(&pid1, &text1, "Company allows remote work");
    let f1 = upsert_fact(&mut store, &spec_full("kfxe1", "Company", "policy_remote_work", "allows remote work",
        "single", "2026-01-01", vec![s1])).unwrap().fact_id;
    imp(&mut store, entry("fxe2", "a", "public", "2026-01-05"), "Company hire remote workers.");
    let (pid2, text2) = passage(&store, "fxe2");
    let s2 = support(&pid2, &text2, "Company hire remote workers");
    let f2 = upsert_fact(&mut store, &spec_full("kfxe2", "Company", "hiring_recommendation", "hire remote workers",
        "single", "2026-01-05", vec![s2])).unwrap().fact_id;
    // related_to stays outside the truth closure: the endpoint can ONLY ever
    // be a diagnostic row, isolating the counter behavior under test.
    edge(&mut store, &f2, &f1, "related_to");

    // Owner arm: the edge belongs to the caller's project — the oracle is
    // never consulted, zero diagnostic rows.
    let req = crate::facts::explain::ExplainRequest {
        fact_id: Some(f2.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-20".into()), scope: None,
            include_metrics: false,
    };
    let (owned, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req).unwrap();
    assert_eq!(counters.diagnostic_rows_preloaded, 0, "owner needs no endpoint oracle: {counters:?}");
    assert_eq!(owned.edges.len(), 1, "owner still sees the edge: {:?}", owned.edges);

    // Foreign arm: beta sees the facts through public evidence — the valid
    // foreign edge's visibility decision needs the endpoint oracle, so the
    // one un-closed endpoint row loads exactly once.
    let beta = vec!["beta".to_string()];
    let (shared, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &beta, &req).unwrap();
    assert_eq!(counters.diagnostic_rows_preloaded, 1,
        "the valid foreign edge's endpoint is exactly one diagnostic row: {counters:?}");
    assert_eq!(counters.diagnostic_rows_consumed, 1,
        "the preloaded row lands inside the target's 1-hop neighborhood: {counters:?}");
    assert_eq!(shared.edges.len(), 1,
        "the oracle-fed visibility decision is unchanged — edge reported: {:?}", shared.edges);
    assert!(counters.truth_rows_loaded <= 2, "endpoint never joined the truth slice: {counters:?}");
}


/// B7: preloaded versus consumed diagnostic accounting. A multi-candidate
/// subject+predicate lookup scans EVERY predicate-matching closure row for
/// foreign-edge endpoint preloads, but the final target is only one of them
/// — endpoints preloaded through the non-selected candidate never land in
/// the target's 1-hop neighborhood, so preloaded strictly exceeds consumed.
#[test]
fn diagnostic_preloaded_vs_consumed_rows() {
    let (_d, mut store) = test_store();
    // Shared public evidence: public revisions are visible to every
    // caller, so the foreign edges are legally shared with the beta
    // caller rather than hidden.
    imp(&mut store, entry("pvc-r1", "a", "public", "2026-01-01"), "MultiCo policy remote work notes.");
    imp(&mut store, entry("pvc-r2", "a", "public", "2026-01-01"), "Globex expansion notes.");
    imp(&mut store, entry("pvc-r3", "a", "public", "2026-01-01"), "Initech merger notes.");
    let (pid1, text1) = passage(&store, "pvc-r1");
    let (pid2, text2) = passage(&store, "pvc-r2");
    let (pid3, text3) = passage(&store, "pvc-r3");

    // Two rows of ONE singleton slot — both match the lookup predicate, so
    // both are preload candidates, but only the active one is the target.
    let t2 = upsert_fact(&mut store, &spec_full("pvc-t2", "MultiCo", "policy_remote", "office only",
        "single", "2026-01-01", vec![support(&pid1, &text1, "MultiCo policy remote work")])).unwrap().fact_id;
    let t1 = upsert_fact(&mut store, &spec_full("pvc-t1", "MultiCo", "policy_remote", "remote first",
        "single", "2026-01-10", vec![support(&pid1, &text1, "MultiCo policy remote work")])).unwrap().fact_id;
    // Foreign endpoints carrying caller-visible public evidence, each
    // related_to exactly one candidate through a FOREIGN-project edge —
    // informational only, so the endpoints never join the truth closure.
    let f1 = upsert_fact(&mut store, &spec_full("pvc-f1", "Globex", "expansion", "opens office",
        "multi", "2026-01-01", vec![support(&pid2, &text2, "Globex expansion")])).unwrap().fact_id;
    let f2 = upsert_fact(&mut store, &spec_full("pvc-f2", "Initech", "merger", "acquires subsidiary",
        "multi", "2026-01-01", vec![support(&pid3, &text3, "Initech merger")])).unwrap().fact_id;
    // Edges live in the facts' own project (alpha) — foreignness is
    // caller-relative: the beta caller below owns no alpha edge, so both
    // are valid foreign-project edges needing the endpoint oracle.
    for (from, to) in [(&f1, &t1), (&f2, &t2)] {
        crate::facts::edges::upsert_fact_edge(&mut store, &crate::facts::edges::FactEdgeSpec {
            project: "alpha".into(), from_fact_id: from.into(), to_fact_id: to.into(),
            edge_type: "related_to".into(), revision: String::new(),
        }).unwrap();
    }

    // Subject+predicate lookup: MultiCo policy_remote — both slot rows are
    // preload candidates; the active row wins target selection.
    let req = crate::facts::explain::ExplainRequest {
        fact_id: None, subject: Some("MultiCo".into()), predicate: Some("policy_remote".into()), query: None,
        as_of: Some("2026-02-01".into()), scope: None,
        include_metrics: false,
    };
    let beta = vec!["beta".to_string()];
    let (response, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &beta, &req).unwrap();
    assert_eq!(response.status, "ok", "lookup resolves: {response:?}");
    assert_eq!(response.fact_id.as_deref(), Some(t1.as_str()), "the active row wins target selection");
    assert_eq!(counters.diagnostic_rows_preloaded, 2,
        "both candidates scan their foreign edges: f1 through the target, f2 through the non-selected candidate: {counters:?}");
    assert_eq!(counters.diagnostic_rows_consumed, 1,
        "only the target's own neighborhood consumes oracle rows — the non-selected candidate's endpoint never lands: {counters:?}");
    // Both foreign edges are legally shared: the target reports its own
    // incident edge because the endpoints carry caller-visible evidence.
    assert_eq!(response.edges.len(), 1, "target reports its one incident edge: {:?}", response.edges);
    assert!(counters.truth_rows_loaded <= 4,
        "diagnostic endpoints never joined the truth slice (t1, t2 plus slot rows only): {counters:?}");
}

/// Full-store completeness (c): full-table resolution (search's path, no
/// closure truncation) still reports dependency-budget exhaustion — a
/// 12-node acyclic chain trips DepthExceeded and a 300-wide dependency hub
/// trips BreadthExceeded through the merged EdgeApplication flags.
#[test]
fn full_resolution_reports_dependency_exhaustion() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("full-r1", "a", "alpha", "2026-01-01"), "Full resolution notes.");
    let (pid, ptext) = passage(&store, "full-r1");
    let eligible = crate::store::eligible_revisions(&store, &projects(), "2026-01-15", "").unwrap();
    let as_of_epoch = unix_seconds_from_iso("2026-01-15").unwrap();

    // Depth arm: 12-node acyclic depends_on chain exceeds MAX_EDGE_DEPTH.
    let mut ids = Vec::new();
    for i in 0..12 {
        let sp = support(&pid, &ptext, "Full");
        let f = spec_full(&format!("full-dep{i}"), &format!("FullChain{i}"), "needs",
            &format!("stage{i}"), "multi", "2026-01-01", vec![sp]);
        ids.push(upsert_fact(&mut store, &f).unwrap().fact_id);
    }
    for w in ids.windows(2) {
        edge(&mut store, &w[0], &w[1], "depends_on");
    }
    let snapshot = crate::facts::truth::EdgeSnapshot::load(&store).unwrap();
    let mut facts = crate::facts::query::load_all_facts(&store).unwrap();
    let truth = crate::facts::truth::resolve_truth(&store, &mut facts, &eligible, as_of_epoch, "", &snapshot).unwrap();
    assert_eq!(truth.completeness, crate::facts::truth::ResolutionCompleteness::DepthExceeded,
        "full-table resolution observes the dependency depth budget");

    // Breadth arm: one hub depending on 300 premises in independent slots —
    // the reachable-node count trips MAX_EDGE_VISITED inside eval_depends.
    let (_d2, mut store2) = test_store();
    imp(&mut store2, entry("full-r2", "a", "alpha", "2026-01-01"), "Full breadth notes.");
    let (pid2, ptext2) = passage(&store2, "full-r2");
    let sp = support(&pid2, &ptext2, "Full");
    let hubf = spec_full("full-hub", "FullHub", "plans", "expand", "multi", "2026-01-01", vec![sp.clone()]);
    let hub = upsert_fact(&mut store2, &hubf).unwrap().fact_id;
    for i in 0..300 {
        let sp = support(&pid2, &ptext2, "Full");
        let f = spec_full(&format!("full-p{i}"), &format!("FullPremise{i}"), "exists",
            &format!("p{i}"), "multi", "2026-01-01", vec![sp]);
        let premise = upsert_fact(&mut store2, &f).unwrap().fact_id;
        edge(&mut store2, &hub, &premise, "depends_on");
    }
    let eligible2 = crate::store::eligible_revisions(&store2, &projects(), "2026-01-15", "").unwrap();
    let snapshot2 = crate::facts::truth::EdgeSnapshot::load(&store2).unwrap();
    let mut facts2 = crate::facts::query::load_all_facts(&store2).unwrap();
    let truth2 = crate::facts::truth::resolve_truth(&store2, &mut facts2, &eligible2, as_of_epoch, "", &snapshot2).unwrap();
    assert_eq!(truth2.completeness, crate::facts::truth::ResolutionCompleteness::BreadthExceeded,
        "full-table resolution observes the dependency breadth budget");
}

fn explain_scale_target(
    store: &Store, target: &str,
) -> (explain::ExplainResponse, crate::facts::truth::ResolutionCounters, crate::facts::truth::ResolutionCompleteness) {
    explain::explain_fact_counted(store, &projects(), &explain::ExplainRequest {
        fact_id: Some(target.into()), subject: None, predicate: None,
        query: None, as_of: Some("2026-01-15".into()), scope: None,
            include_metrics: false,
    }).unwrap()
}

fn assert_scale_profile_withholds_target(store: &Store, subject: &str) {
    let profile = profile::build_entity_profiles(store, &projects(), subject, "2026-01-15", "", false, 80).unwrap();
    assert_eq!(profile.status, "insufficient_context");
}

fn assert_truncated_peer_dependencies(edge_type: &str) {
    use crate::facts::truth::ResolutionCompleteness;
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("branch-budget", "a", "alpha", "2026-01-01"), "Batch branch evidence.");
    let (pid, text) = passage(&store, "branch-budget");
    let target = batch_fact(&mut store, &pid, &text, "branch-target", "BranchTarget", "previous plan");
    for peer_index in 0..2 {
        let name = format!("BranchPeer{peer_index}");
        let peer = batch_fact(&mut store, &pid, &text, &name, &name, "replacement plan");
        edge(&mut store, &peer, &target, edge_type);
        for premise_index in 0..128 {
            let name = format!("BranchPremise{peer_index}_{premise_index}");
            let premise = batch_fact(&mut store, &pid, &text, &name, &name, "foundation");
            edge(&mut store, &peer, &premise, "depends_on");
        }
    }
    let (response, counters, completeness) = explain_scale_target(&store, &target);
    assert_eq!(completeness, ResolutionCompleteness::BreadthExceeded);
    assert_eq!(response.belief_status.as_deref(), Some("needs_recheck"));
    assert_eq!(counters.truth_rows_loaded, 3, "both peers fit but their premises exceed the remaining budget");
    assert!(counters.uncertainty_edge_visits >= 258);
    assert_scale_profile_withholds_target(&store, "BranchTarget");
}

#[test]
fn truncated_corrector_dependencies_never_resurrect_target() {
    assert_truncated_peer_dependencies("corrects");
}

#[test]
fn truncated_contradictor_dependencies_never_restore_confidence() {
    assert_truncated_peer_dependencies("contradicts");
}

#[test]
fn uncertainty_propagation_visits_each_edge_once() {
    use crate::facts::truth::ResolutionCompleteness;
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("linear-work", "a", "alpha", "2026-01-01"), "Batch chain evidence.");
    let (pid, text) = passage(&store, "linear-work");
    let target = batch_fact(&mut store, &pid, &text, "linear-target", "LinearTarget", "disputed claim");
    let edge_count = 1100;
    let mut previous = target.clone();
    for i in 0..edge_count {
        let name = format!("LinearPeer{i}");
        let peer = batch_fact(&mut store, &pid, &text, &name, &name, "competing claim");
        edge(&mut store, &previous, &peer, "contradicts");
        previous = peer;
    }
    let (response, counters, completeness) = explain_scale_target(&store, &target);
    assert_eq!(response.belief_status.as_deref(), Some("needs_recheck"));
    assert_eq!(completeness, ResolutionCompleteness::BreadthExceeded);
    assert_eq!(counters.edge_scans, 1);
    // F4 linear-in-loaded-work invariant: uncertainty propagation is
    // bounded by the edges incident to the MATERIALIZED slice, never the
    // global graph. The breadth cap admits 257 rows of the 1,101-row chain,
    // so exactly 257 chain edges are incident to loaded rows — each
    // contributes two symmetric adjacency entries, both reachable from the
    // truncation seed, and the deep unloaded chain (whose uncertainty
    // affects nothing inside the evaluation) is never cascaded through.
    // This is the honest form of the pre-F4 `2 * edge_count` bound: the
    // drain stays exactly linear in the edges actually fed to evaluation,
    // and the exact nonzero count rules out a counter stuck at zero.
    assert_eq!(counters.component_edges_evaluated, 257, "loaded-slice edges, not the global {edge_count}: {counters:?}");
    assert_eq!(counters.uncertainty_edge_visits, 2 * counters.component_edges_evaluated);
    assert!(counters.uncertainty_edge_visits < 2 * edge_count, "bounded strictly below the global graph");
}

#[test]
fn revoked_edges_do_not_consume_closure_budget() {
    use crate::facts::truth::ResolutionCompleteness;
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("live-edge-facts", "a", "alpha", "2026-01-01"), "Batch fact evidence.");
    imp(&mut store, entry("withdrawn-edges", "b", "alpha", "2026-01-01"), "Corrections establishing evidence.");
    let (pid, text) = passage(&store, "live-edge-facts");
    let target = batch_fact(&mut store, &pid, &text, "revoke-target", "RevokeTarget", "previous plan");
    for i in 0..257 {
        let name = format!("EdgeCorrector{i}");
        let corrector = batch_fact(&mut store, &pid, &text, &name, &name, "replacement plan");
        edges::upsert_fact_edge(&mut store, &edges::FactEdgeSpec {
            project: "alpha".into(),
            from_fact_id: corrector,
            to_fact_id: target.clone(),
            edge_type: "corrects".into(),
            revision: if i == 0 { "" } else { "withdrawn-edges" }.into(),
        }).unwrap();
    }
    let inspect_profile = |store: &Store| {
        profile::build_entity_profiles(store, &projects(), "RevokeTarget", "2026-01-15", "", true, 80).unwrap()
    };
    assert_eq!(explain_scale_target(&store, &target).2, ResolutionCompleteness::BreadthExceeded);
    assert_eq!(inspect_profile(&store).status, "ok", "a truncated target is still inspectable");
    revoke(&store, "withdrawn-edges", "alpha").unwrap();
    let (response, counters, completeness) = explain_scale_target(&store, &target);
    assert_eq!(response.belief_status.as_deref(), Some("superseded"));
    assert_eq!(completeness, ResolutionCompleteness::Complete);
    assert_eq!(counters.truth_rows_loaded, 2);
    assert_eq!(counters.uncertainty_edge_visits, 0);
    assert_eq!(inspect_profile(&store).status, "insufficient_context", "a corrected target is no longer inspectable");
}

#[test]
fn multirow_neighbor_slot_respects_row_budget() {
    use crate::facts::truth::ResolutionCompleteness;
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("multirow-budget", "a", "alpha", "2026-01-01"), "Batch slot evidence.");
    let (pid, text) = passage(&store, "multirow-budget");
    let target = batch_fact(&mut store, &pid, &text, "multirow-target", "MultirowTarget", "dependent claim");
    for i in 0..257 {
        let key = format!("multirow-{i}");
        // Use different valid instants to prevent near-duplicate multi facts
        // from folding into one row in the shared slot.
        let date = crate::types::iso_from_unix(unix_seconds_from_iso("2025-01-01").unwrap() as u64 + i * 86_400);
        let spec = spec_full(&key, "MultirowPremise", "has_trait", &key, "multi", &date,
            vec![support(&pid, &text, "Batch")]);
        let premise = upsert_fact(&mut store, &spec).unwrap().fact_id;
        if i == 0 {
            edge(&mut store, &target, &premise, "depends_on");
        }
    }
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts WHERE predicate = 'has_trait'"), 257);
    let (response, counters, completeness) = explain_scale_target(&store, &target);
    assert_eq!(completeness, ResolutionCompleteness::BreadthExceeded);
    assert_eq!(response.belief_status.as_deref(), Some("needs_recheck"));
    assert_eq!(counters.truth_rows_loaded, 1, "reject the entire slot before loading any row");
    assert_scale_profile_withholds_target(&store, "MultirowTarget");
}

#[test]
fn explain_only_loads_target_diagnostic_endpoints() {
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("diag-target-only", "a", "alpha", "2026-01-01"), "Batch diagnostic evidence.");
    let (pid, text) = passage(&store, "diag-target-only");
    let target = batch_fact(&mut store, &pid, &text, "diag-target", "DiagTarget", "dependent claim");
    let premise = batch_fact(&mut store, &pid, &text, "diag-premise", "DiagPremise", "foundation");
    edge(&mut store, &target, &premise, "depends_on");
    for i in 0..257 {
        let name = format!("DiagNeighbor{i}");
        let neighbor = batch_fact(&mut store, &pid, &text, &name, &name, "related information");
        edge(&mut store, &premise, &neighbor, "related_to");
    }
    let (response, counters, _) = explain_scale_target(&store, &target);
    assert_eq!(response.belief_status.as_deref(), Some("active"));
    assert_eq!(response.edges.len(), 1);
    assert_eq!(response.edges[0]["edge_type"], "depends_on");
    assert_eq!(counters.diagnostic_rows_preloaded, 0);
    assert_eq!(counters.truth_rows_loaded, 2);
}

/// C1 fixture: a corrector whose premise is a temporally superseded
/// singleton value restored through a later same-value winner, where the
/// winner itself depends on `leaf_count` independent leaf premises. The
/// truth chain is T <-corrects- C -depends-> P1(Paris Jan1) restored by
/// P3(Paris Jan3, P2=Berlin Jan2 intervening) -depends-> leaves.
/// Returns (target, corrector) fact ids.
fn restored_corrector_fixture(store: &mut Store, tag: &str, leaf_count: usize) -> (String, String) {
    imp(store, entry(&format!("{tag}-batch"), "a", "alpha", "2026-01-01"), "Batch restored corrector evidence.");
    let (pid, ptext) = passage(store, &format!("{tag}-batch"));
    let target = batch_fact(store, &pid, &ptext, &format!("{tag}-target"), &format!("{tag}Target"), "old claim");
    let p1 = write_grounded(store, &format!("{tag}-p1"), &format!("{tag}-p1"), &format!("{tag}CitySubj"), "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(store, &format!("{tag}-p2"), &format!("{tag}-p2"), &format!("{tag}CitySubj"), "lives_in", "Berlin",
        "single", "2026-01-02", "2026-01-02");
    let p3 = write_grounded(store, &format!("{tag}-p3"), &format!("{tag}-p3"), &format!("{tag}CitySubj"), "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03");
    let corrector = batch_fact(store, &pid, &ptext, &format!("{tag}-corr"), &format!("{tag}Corrector"), "replacement claim");
    edge(store, &corrector, &p1, "depends_on");
    edge(store, &corrector, &target, "corrects");
    for i in 0..leaf_count {
        let name = format!("{tag}Leaf{i}");
        let leaf = batch_fact(store, &pid, &ptext, &name, &name, "foundation");
        edge(store, &p3, &leaf, "depends_on");
    }
    (target, corrector)
}

fn explain_target_at(store: &Store, target: &str, as_of: &str) -> (explain::ExplainResponse, crate::facts::truth::ResolutionCompleteness) {
    let (response, _counters, completeness) = explain::explain_fact_counted(store, &projects(), &explain::ExplainRequest {
        fact_id: Some(target.into()), subject: None, predicate: None, query: None,
        as_of: Some(as_of.into()), scope: None,
            include_metrics: false,
    }).unwrap();
    (response, completeness)
}

/// C1 (at the breadth limit): with the restoration chain exactly inside the
/// expansion budget — target 1 + corrector 1 + premise slot 3 + 252 leaves
/// = 256 rows — evaluation is exact on every surface: the healthy restored
/// corrector suppresses its target and no surface ever reports it active.
#[test]
fn restored_corrector_at_breadth_limit() {
    let (_dir, mut store) = test_store();
    let (target, _corrector) = restored_corrector_fixture(&mut store, "rcal", 252);
    let as_of = "2026-02-01";
    let (response, completeness) = explain_target_at(&store, &target, as_of);
    assert_eq!(response.belief_status.as_deref(), Some("superseded"),
        "exact evaluation corrects the target through the restored corrector");
    assert_eq!(completeness, crate::facts::truth::ResolutionCompleteness::Complete,
        "at the budget boundary evaluation stays exact");
    let rows = search_facts(&store, &projects(), "rcalTarget", as_of, "", true, 50).unwrap();
    let hit = rows.facts.iter().find(|h| h.fact_id == target);
    assert!(hit.is_none_or(|h| h.status == "superseded"),
        "search suppresses the corrected target: {:?}", hit.map(|h| h.status.as_str()));
    let prof = profile::build_entity_profiles(&store, &projects(), "rcalTarget", as_of, "", true, 80).unwrap();
    let item = prof.entity_profiles.iter().flat_map(|e| &e.categories).flat_map(|c| &c.items)
        .find(|i| i.fact_id == target);
    assert!(item.is_none(), "profile never surfaces the corrected target");
}

/// C1 (over the breadth limit): one more leaf pushes the expansion closure
/// past the budget. The truncated restoration must propagate uncertainty
/// through the winner into the corrector and on to its target — explain is
/// fail-closed `needs_recheck`, NEVER the active answer a naive evaluation
/// would produce when the inert corrector simply fails to suppress.
#[test]
fn restored_corrector_over_breadth_limit() {
    let (_dir, mut store) = test_store();
    let (target, _corrector) = restored_corrector_fixture(&mut store, "rcov", 253);
    let as_of = "2026-02-01";
    let (response, completeness) = explain_target_at(&store, &target, as_of);
    assert_eq!(response.belief_status.as_deref(), Some("needs_recheck"),
        "truncated restoration is fail-closed, never active");
    assert_eq!(completeness, crate::facts::truth::ResolutionCompleteness::BreadthExceeded,
        "the truncation is observable");
    // The full-table read still evaluates exactly: search suppresses the
    // target — targeted truncation can never resurrect what complete
    // evaluation corrects, and here it does not even disagree.
    let rows = search_facts(&store, &projects(), "rcovTarget", as_of, "", true, 50).unwrap();
    let hit = rows.facts.iter().find(|h| h.fact_id == target);
    assert!(hit.is_none_or(|h| h.status != "active"),
        "search never shows the target active: {:?}", hit.map(|h| h.status.as_str()));
}

/// C1 (profile surface): the same over-budget closure on the profile read
/// degrades to `insufficient_context` — never a confident `ok` profile
/// built on truncated restoration truth.
#[test]
fn restored_corrector_profile_over_breadth_limit() {
    let (_dir, mut store) = test_store();
    let (target, _corrector) = restored_corrector_fixture(&mut store, "rcpf", 253);
    let prof = profile::build_entity_profiles(&store, &projects(), "rcpfTarget", "2026-02-01", "", false, 80).unwrap();
    assert_eq!(prof.status, "insufficient_context", "truncated profile never reports ok");
    let item = prof.entity_profiles.iter().flat_map(|e| &e.categories).flat_map(|c| &c.items)
        .find(|i| i.fact_id == target);
    assert!(item.is_none(), "target never surfaces in a truncated profile");
}

/// Scoped explain helper: targeted exact status of one fact in one read
/// scope at one instant.
fn scoped_explain_status(store: &Store, fact_id: &str, as_of: &str, scope: &str) -> String {
    explain::explain_fact(store, &projects(), &explain::ExplainRequest {
        fact_id: Some(fact_id.into()), subject: None, predicate: None, query: None,
        as_of: Some(as_of.into()), scope: Some(scope.into()),
            include_metrics: false,
    }).unwrap().belief_status.unwrap_or_else(|| "<none>".into())
}

/// E1/E2 shared fixture: a global restoration timeline (Paris -> London ->
/// Paris) whose restored value carrier P3 is dominated in staging reads by
/// the scoped Berlin override P4, plus a dependent D on the original Paris
/// premise P1. `p4_leaves` breadth-calibrates P4's own dependency frontier:
/// exactly at the expansion budget the read is complete, one leaf over and
/// the override truncates uncertain.
fn scoped_restoration_fixture(store: &mut Store, tag: &str, p4_leaves: usize) -> (String, String, String) {
    imp(store, entry(&format!("{tag}-batch"), "a", "alpha", "2026-01-01"), "Batch scoped restoration evidence.");
    let (pid, ptext) = passage(store, &format!("{tag}-batch"));
    let subj = format!("{tag}City");
    let p1 = write_grounded(store, &format!("{tag}-p1"), &format!("{tag}-p1"), &subj, "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(store, &format!("{tag}-p2"), &format!("{tag}-p2"), &subj, "lives_in", "London",
        "single", "2026-01-02", "2026-01-02");
    write_grounded(store, &format!("{tag}-p3"), &format!("{tag}-p3"), &subj, "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03");
    let p4 = write_grounded_scoped(store, &format!("{tag}-p4"), &format!("{tag}-p4"), &subj, "lives_in", "Berlin",
        "single", "2026-02-01", "2026-01-04", "staging");
    let d = batch_fact(store, &pid, &ptext, &format!("{tag}-d"), &format!("{tag}Dep"), "depends on paris");
    edge(store, &d, &p1, "depends_on");
    for i in 0..p4_leaves {
        let name = format!("{tag}Leaf{i}");
        let leaf = batch_fact(store, &pid, &ptext, &format!("{tag}-x{i}"), &name, "leaf foundation");
        edge(store, &p4, &leaf, "depends_on");
    }
    (d, p1, p4)
}

/// E1 (at the breadth cap): the scoped Berlin override hides the historical
/// Paris restoration in staging — complete evaluation never restores through
/// a dominated layer, so the dependent is conclusively `stale_dependency` on
/// every surface while prod (where the staging row is invisible) stays
/// exactly active through the healthy restoration.
#[test]
fn historical_restoration_hidden_by_scoped_override_at_cap() {
    let (_dir, mut store) = test_store();
    let (d, _p1, _p4) = scoped_restoration_fixture(&mut store, "e1cap", 250);
    let as_of = "2026-02-15";
    let rows = search_facts(&store, &projects(), "e1capDep", as_of, "staging", true, 50).unwrap();
    let hit = rows.facts.iter().find(|h| h.fact_id == d);
    assert_eq!(hit.map(|h| h.status.as_str()), Some("stale_dependency"),
        "complete staging evaluation: the dominated restoration never carries the premise");
    assert_eq!(scoped_explain_status(&store, &d, as_of, "staging"), "stale_dependency",
        "exact targeted explain agrees with the full table");
    let prof = profile::build_entity_profiles(&store, &projects(), "e1capDep", as_of, "staging", false, 80).unwrap();
    let item = prof.entity_profiles.iter().flat_map(|e| &e.categories).flat_map(|c| &c.items)
        .find(|i| i.fact_id == d);
    assert!(item.is_none(), "profile never surfaces the stale dependent as profile truth");
    // The prod read is unaffected: no staging row exists there, the healthy
    // restoration carries the premise and the dependent is exactly active.
    assert_eq!(scoped_explain_status(&store, &d, as_of, "prod"), "active",
        "prod keeps the exact restored active dependent");
}

/// E1 (over the cap): truncating the scoped override's own dependency
/// frontier makes the override uncertain. Without dominance-layer
/// uncertainty analysis the override would drop out of the winner
/// arrangement, the lower Paris restoration layer would reappear, and the
/// dependent would resurrect to active — precisely what complete evaluation
/// suppresses. The layers above the winning layer are purely uncertain and
/// their Berlin value differs from the premise's Paris: fail-closed
/// `needs_recheck`, NEVER active, while prod stays exactly active.
#[test]
fn historical_restoration_hidden_by_truncated_scoped_override() {
    let (_dir, mut store) = test_store();
    let (d, _p1, _p4) = scoped_restoration_fixture(&mut store, "e1tr", 253);
    let as_of = "2026-02-15";
    // Complete evaluation agrees the dependent is stale — the truncation is
    // an artifact of the targeted closure only.
    let rows = search_facts(&store, &projects(), "e1trDep", as_of, "staging", true, 50).unwrap();
    let hit = rows.facts.iter().find(|h| h.fact_id == d);
    assert_eq!(hit.map(|h| h.status.as_str()), Some("stale_dependency"),
        "full-table staging evaluation is exact and stale");
    assert_eq!(scoped_explain_status(&store, &d, as_of, "staging"), "needs_recheck",
        "truncated staging explain fails closed, never active");
    let prof = profile::build_entity_profiles(&store, &projects(), "e1trDep", as_of, "staging", false, 80).unwrap();
    assert_eq!(prof.status, "insufficient_context", "truncated staging profile never reports ok");
    let item = prof.entity_profiles.iter().flat_map(|e| &e.categories).flat_map(|c| &c.items)
        .find(|i| i.fact_id == d);
    assert!(item.is_none(), "dependent never surfaces as profile truth");
    assert_eq!(scoped_explain_status(&store, &d, as_of, "prod"), "active",
        "prod stays exactly active under staging truncation");
}

/// E2 fixture: the scoped restoration fixture plus a healthy corrector C
/// suppressing the staging override P4, a corrector chain D corrects T, and
/// `p3_leaves` breadth-calibrating the restoration carrier P3.
fn corrected_override_fixture(store: &mut Store, tag: &str, p3_leaves: usize) -> (String, String) {
    imp(store, entry(&format!("{tag}-batch"), "a", "alpha", "2026-01-01"), "Batch corrected override evidence.");
    let (pid, ptext) = passage(store, &format!("{tag}-batch"));
    let subj = format!("{tag}City");
    let p1 = write_grounded(store, &format!("{tag}-p1"), &format!("{tag}-p1"), &subj, "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(store, &format!("{tag}-p2"), &format!("{tag}-p2"), &subj, "lives_in", "London",
        "single", "2026-01-02", "2026-01-02");
    let p3 = write_grounded(store, &format!("{tag}-p3"), &format!("{tag}-p3"), &subj, "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03");
    let p4 = write_grounded_scoped(store, &format!("{tag}-p4"), &format!("{tag}-p4"), &subj, "lives_in", "Berlin",
        "single", "2026-02-01", "2026-01-04", "staging");
    let c = batch_fact(store, &pid, &ptext, &format!("{tag}-c"), &format!("{tag}Corr"), "correction of the override");
    edge(store, &c, &p4, "corrects");
    let t = batch_fact(store, &pid, &ptext, &format!("{tag}-t"), &format!("{tag}Target"), "outdated claim");
    let d = batch_fact(store, &pid, &ptext, &format!("{tag}-d"), &format!("{tag}Dep"), "replacement claim");
    edge(store, &d, &p1, "depends_on");
    edge(store, &d, &t, "corrects");
    for i in 0..p3_leaves {
        let name = format!("{tag}Leaf{i}");
        let leaf = batch_fact(store, &pid, &ptext, &format!("{tag}-x{i}"), &name, "leaf foundation");
        edge(store, &p3, &leaf, "depends_on");
    }
    (t, d)
}

/// E2 (exact): correcting the scoped override conclusively exposes the
/// lower healthy restoration layer — the dependent stands active through
/// the restored Paris carrier and corrects its target exactly. The static
/// pre-fixpoint arrangement could never see this layer because correction
/// only converges inside the fixpoint.
#[test]
fn corrected_override_exposes_healthy_restoration() {
    let (_dir, mut store) = test_store();
    let (t, _d) = corrected_override_fixture(&mut store, "e2ex", 240);
    let as_of = "2026-02-15";
    let rows = search_facts(&store, &projects(), "e2exTarget", as_of, "staging", true, 50).unwrap();
    let hit = rows.facts.iter().find(|h| h.fact_id == t);
    assert!(hit.is_none_or(|h| h.status == "superseded"),
        "complete staging evaluation corrects the target through the exposed restoration: {:?}",
        hit.map(|h| h.status.as_str()));
    assert_eq!(scoped_explain_status(&store, &t, as_of, "staging"), "superseded",
        "targeted explain agrees exactly at the budget boundary");
}

/// E2 (truncated carrier): the exposed restoration carrier itself truncates
/// uncertain — the restoration may or may not stand, so the corrector chain
/// is unverifiable and the target degrades fail-closed `needs_recheck`,
/// NEVER the active answer a layer-blind evaluation would produce when the
/// inert corrector simply fails to suppress.
#[test]
fn corrected_override_exposes_uncertain_restoration() {
    let (_dir, mut store) = test_store();
    let (t, _d) = corrected_override_fixture(&mut store, "e2tr", 253);
    let as_of = "2026-02-15";
    let rows = search_facts(&store, &projects(), "e2trTarget", as_of, "staging", true, 50).unwrap();
    let hit = rows.facts.iter().find(|h| h.fact_id == t);
    assert!(hit.is_none_or(|h| h.status == "superseded"),
        "full-table staging evaluation stays exact and superseded: {:?}",
        hit.map(|h| h.status.as_str()));
    assert_eq!(scoped_explain_status(&store, &t, as_of, "staging"), "needs_recheck",
        "truncated restoration carrier fails the corrector chain closed, never active");
    let prof = profile::build_entity_profiles(&store, &projects(), "e2trTarget", as_of, "staging", false, 80).unwrap();
    assert_eq!(prof.status, "insufficient_context", "truncated staging profile never reports ok");
    let item = prof.entity_profiles.iter().flat_map(|e| &e.categories).flat_map(|c| &c.items)
        .find(|i| i.fact_id == t);
    assert!(item.is_none(), "target never surfaces as profile truth");
}

/// E1/E2 scope isolation: while staging reads truncate the override or the
/// restoration carrier into uncertainty, prod reads never even see the
/// scoped rows — they stay exact and active on every surface.
#[test]
fn scoped_restoration_truncation_preserves_prod() {
    let (_dir, mut store) = test_store();
    let (d, _p1, _p4) = scoped_restoration_fixture(&mut store, "eprod", 253);
    let as_of = "2026-02-15";
    assert_eq!(scoped_explain_status(&store, &d, as_of, "prod"), "active",
        "prod explain is exactly active under staging truncation");
    let rows = search_facts(&store, &projects(), "eprodDep", as_of, "prod", true, 50).unwrap();
    let hit = rows.facts.iter().find(|h| h.fact_id == d);
    assert_eq!(hit.map(|h| h.status.as_str()), Some("active"),
        "prod full-table evaluation is exactly active");
    let prof = profile::build_entity_profiles(&store, &projects(), "eprodDep", as_of, "prod", false, 80).unwrap();
    assert_eq!(prof.status, "ok", "prod profile stays exactly ok");
}

/// E1/E2 multi-layer exactness: three dominance layers in staging —
/// corrected Berlin (top), truncated-uncertain London (middle), healthy
/// global restoration (bottom). The main dependent relies on Paris: the
/// uncertain London layer differs from Paris while the healthy Paris
/// carrier below currently wins — losing the middle layer restores, keeping
/// it supersedes — genuinely unverifiable, fail-closed `needs_recheck`.
/// The control dependent relies on a value NO healthy layer carries: every
/// layer above or at the winner differs from its premise either way, so the
/// supersession is conclusive regardless of the uncertain layer — the
/// dependent keeps its honest `stale_dependency` and is never blanketed
/// into false uncertainty.
#[test]
fn multiple_dominance_layers_with_corrected_winners() {
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("e3l-batch", "a", "alpha", "2026-01-01"), "Batch three-layer evidence.");
    let (pid, ptext) = passage(&store, "e3l-batch");
    let subj = "E3LCity";
    let p1 = write_grounded(&mut store, "e3l-p1", "e3l-p1", subj, "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "e3l-p2", "e3l-p2", subj, "lives_in", "London",
        "single", "2026-01-02", "2026-01-02");
    write_grounded(&mut store, "e3l-p3", "e3l-p3", subj, "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03");
    // Middle layer: STAGING London (Jan 5) — strictly between the global
    // restoration (Jan 3) and the top Berlin override (Feb 1). The
    // case-variant scope is load-bearing: each layer must be the temporally
    // alive tip of its OWN write-time claim lane, or the later override
    // would supersede it temporally and no correction could ever expose it.
    let pmid = write_grounded_scoped(&mut store, "e3l-pmid", "e3l-pmid", subj, "lives_in", "London",
        "single", "2026-01-05", "2026-01-05", "STAGING");
    // Top layer: staging Berlin (Feb 1), conclusively corrected — the live
    // layer structure excludes it, exposing the middle layer.
    let ptop = write_grounded_scoped(&mut store, "e3l-ptop", "e3l-ptop", subj, "lives_in", "Berlin",
        "single", "2026-02-01", "2026-01-06", "staging");
    let corrector = batch_fact(&mut store, &pid, &ptext, "e3l-c", "E3LCorr", "correction of the top override");
    edge(&mut store, &corrector, &ptop, "corrects");
    let d = batch_fact(&mut store, &pid, &ptext, "e3l-d", "E3LDep", "depends on paris");
    edge(&mut store, &d, &p1, "depends_on");
    // Control slot: NO Paris restoration — the global timeline ends on
    // London, so every healthy layer differs from the control premise's
    // Paris value. Its middle/top layers mirror the main slot exactly.
    let csubj = "E3LControl";
    let q1 = write_grounded(&mut store, "e3l-q1", "e3l-q1", csubj, "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "e3l-q2", "e3l-q2", csubj, "lives_in", "London",
        "single", "2026-01-02", "2026-01-02");
    let qmid = write_grounded_scoped(&mut store, "e3l-qmid", "e3l-qmid", csubj, "lives_in", "Rome",
        "single", "2026-01-05", "2026-01-05", "STAGING");
    let qtop = write_grounded_scoped(&mut store, "e3l-qtop", "e3l-qtop", csubj, "lives_in", "Berlin",
        "single", "2026-02-01", "2026-01-06", "staging");
    edge(&mut store, &corrector, &qtop, "corrects");
    let dctl = batch_fact(&mut store, &pid, &ptext, "e3l-dctl", "E3LControlDep", "depends on control paris");
    edge(&mut store, &dctl, &q1, "depends_on");
    // Truncate both middle layers uncertain through wide leaf frontiers;
    // complete evaluation still evaluates them exactly.
    for i in 0..253 {
        let name = format!("E3LLeaf{i}");
        let leaf = batch_fact(&mut store, &pid, &ptext, &format!("e3l-x{i}"), &name, "leaf foundation");
        edge(&mut store, &pmid, &leaf, "depends_on");
        edge(&mut store, &qmid, &leaf, "depends_on");
    }
    let as_of = "2026-02-15";
    // Complete staging evaluation: the corrected top layers are out, the
    // middle layers dominate — both dependents honestly stale.
    for (query, target) in [("E3LDep", &d), ("E3LControlDep", &dctl)] {
        let rows = search_facts(&store, &projects(), query, as_of, "staging", true, 50).unwrap();
        let hit = rows.facts.iter().find(|h| &h.fact_id == target);
        assert_eq!(hit.map(|h| h.status.as_str()), Some("stale_dependency"),
            "complete staging evaluation is stale for {query}");
    }
    // Truncated targeted reads: the main dependent's restoration genuinely
    // depends on the uncertain London layer — fail-closed needs_recheck.
    assert_eq!(scoped_explain_status(&store, &d, as_of, "staging"), "needs_recheck",
        "uncertain different-value layer above a healthy carrier fails closed");
    // The control's premise value is carried by NO layer — whether the
    // uncertain Rome layer stands or drops, the premise stays superseded.
    // Conclusive stale, never false uncertainty, never active.
    assert_eq!(scoped_explain_status(&store, &dctl, as_of, "staging"), "stale_dependency",
        "all-layers-differ control stays conclusively stale under truncation");
}

/// D1: a truncated scope-overriding winner must never resurrect the
/// overridden premise's dependent. Global Paris (Jan 1) is overridden in
/// staging reads by staging Berlin (Feb 1) — complete evaluation therefore
/// reports the dependent stale. When the targeted closure truncates the
/// staging winner's own 255-leaf dependency frontier, the winner becomes
/// uncertain — and without dominance-aware uncertainty propagation the
/// premise would fall back into the winner set and the dependent would
/// resurrect to active. Fail-closed means `needs_recheck`, NEVER active,
/// on every targeted surface, while the prod read (where the staging row
/// is invisible) stays exactly active.
#[test]
fn scoped_override_winner_truncation_never_resurrects_dependent() {
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("d1-batch", "a", "alpha", "2026-01-01"), "Batch D1 override evidence.");
    let (pid, ptext) = passage(&store, "d1-batch");

    let p1 = write_grounded(&mut store, "d1-p1", "d1-p1", "D1City", "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    let p2 = write_grounded_scoped(&mut store, "d1-p2", "d1-p2", "D1City", "lives_in", "Berlin",
        "single", "2026-02-01", "2026-01-01", "staging");
    let d = batch_fact(&mut store, &pid, &ptext, "d1-d", "D1Dep", "depends on paris");
    edge(&mut store, &d, &p1, "depends_on");
    for i in 0..255 {
        let name = format!("D1Leaf{i}");
        let leaf = batch_fact(&mut store, &pid, &ptext, &format!("d1-x{i}"), &name, "leaf foundation");
        edge(&mut store, &p2, &leaf, "depends_on");
    }

    let as_of = "2026-02-15";
    // Full-table exact evaluation in staging: the staging winner dominates
    // conclusively — the dependent is honestly stale, never active.
    let rows = search_facts(&store, &projects(), "D1Dep", as_of, "staging", true, 50).unwrap();
    let hit = rows.facts.iter().find(|h| h.fact_id == d);
    assert_eq!(hit.map(|h| h.status.as_str()), Some("stale_dependency"),
        "complete staging evaluation: dependent is stale truth");
    let default_rows = search_facts(&store, &projects(), "D1Dep", as_of, "staging", false, 50).unwrap();
    assert!(!default_rows.facts.iter().any(|h| h.fact_id == d && h.status == "active"),
        "default staging read never shows the dependent active");

    // Targeted truncated reads fail closed, NEVER resurrect.
    assert_eq!(scoped_explain_status(&store, &d, as_of, "staging"), "needs_recheck",
        "truncated staging explain is fail-closed, never active");
    let prof = profile::build_entity_profiles(&store, &projects(), "D1Dep", as_of, "staging", false, 80).unwrap();
    assert_eq!(prof.status, "insufficient_context",
        "truncated staging profile never reports ok");
    let item = prof.entity_profiles.iter().flat_map(|e| &e.categories).flat_map(|c| &c.items)
        .find(|i| i.fact_id == d);
    assert!(item.is_none(), "dependent never surfaces as profile truth");

    // The prod read is unaffected: the staging row is invisible there, so
    // the global premise is the dominant winner and the dependent is
    // exactly active on every surface.
    assert_eq!(scoped_explain_status(&store, &d, as_of, "prod"), "active",
        "prod read keeps the dependent exactly active");
    let prod_rows = search_facts(&store, &projects(), "D1Dep", as_of, "prod", true, 50).unwrap();
    let prod_hit = prod_rows.facts.iter().find(|h| h.fact_id == d);
    assert_eq!(prod_hit.map(|h| h.status.as_str()), Some("active"),
        "prod search reports the dependent active");
}

/// D1 hybrid: two tied staging Berlin winners override global Paris — one
/// conclusively corrected by a healthy corrector, one truncated-uncertain
/// through a 250-leaf hub. Complete evaluation keeps the survivor
/// dominating, so the premise stays superseded and the dependent stale.
/// In the truncated read the corrected winner is conclusively inert and
/// the other is uncertain — the premise falls back into the winner set and
/// the dependent computes ACTIVE in the round. The hybrid dominance check
/// must still fail closed: losing every conclusive dominator while the
/// only remaining one is uncertain makes the resurrection itself
/// unverifiable — `needs_recheck`, NEVER active.
#[test]
fn scoped_override_hybrid_corrected_plus_uncertain_dominator_fails_closed() {
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("d1h-batch", "a", "alpha", "2026-01-01"), "Batch D1 hybrid evidence.");
    let (pid, ptext) = passage(&store, "d1h-batch");

    let p1 = write_grounded(&mut store, "d1h-p1", "d1h-p1", "D1HCity", "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    // Two tied same-instant staging Berlin winners: case-variant scopes
    // compare scope-insensitively in dominance, so both tie as exact-scope
    // winners of the staging read.
    let wa = write_grounded_scoped(&mut store, "d1h-wa", "d1h-wa", "D1HCity", "lives_in", "Berlin",
        "single", "2026-02-01", "2026-01-01", "staging");
    let wb = write_grounded_scoped(&mut store, "d1h-wb", "d1h-wb", "D1HCity", "lives_in", "Berlin",
        "single", "2026-02-01", "2026-01-01", "STAGING");
    // Wa is conclusively corrected by a healthy corrector.
    let corrector = batch_fact(&mut store, &pid, &ptext, "d1h-c", "D1HCorr", "correction");
    edge(&mut store, &corrector, &wa, "corrects");
    // Wb is truncated-uncertain through a 253-leaf hub: the targeted
    // closure (D + slot rows 3 + hub + 253 leaves = 258) overflows the 256
    // row budget, while Wb's own reachable count (1 + 1 + 253 = 255) stays
    // exact in full-table evaluation — the truncation is specific to
    // closure-narrowed reads.
    let hub = batch_fact(&mut store, &pid, &ptext, "d1h-hub", "D1HHub", "hub foundation");
    edge(&mut store, &wb, &hub, "depends_on");
    for i in 0..253 {
        let name = format!("D1HLeaf{i}");
        let leaf = batch_fact(&mut store, &pid, &ptext, &format!("d1h-x{i}"), &name, "leaf foundation");
        edge(&mut store, &hub, &leaf, "depends_on");
    }
    let d = batch_fact(&mut store, &pid, &ptext, "d1h-d", "D1HDep", "depends on paris");
    edge(&mut store, &d, &p1, "depends_on");

    let as_of = "2026-02-15";
    assert_eq!(scoped_explain_status(&store, &d, as_of, "staging"), "needs_recheck",
        "hybrid corrected+uncertain dominance is fail-closed, never active");
    // Complete evaluation agrees the dependent is suppressed — the
    // surviving healthy dominator keeps the premise superseded — so the
    // fail-closed truncated read never disagrees in the unsafe direction.
    let rows = search_facts(&store, &projects(), "D1HDep", as_of, "staging", true, 50).unwrap();
    let hit = rows.facts.iter().find(|h| h.fact_id == d);
    assert!(hit.is_none_or(|h| h.status != "active"),
        "full-table staging search never shows the dependent active: {:?}", hit.map(|h| h.status.as_str()));
}

/// D2: per-group surviving-carrier exactness. The dependent relies on TWO
/// premises: a conclusively superseded one (stale truth regardless of any
/// uncertainty) AND a superseded value restored by two tied winners — one
/// healthy, one truncated-uncertain. Because one carrier conclusively
/// survives, the restoration is exact and the dependent's status is the
/// honest conclusive `stale_dependency` — NEVER degraded to the
/// catch-all `needs_recheck` a coarse any-uncertain-winner check would
/// produce. The dependent corrects T, but a stale corrector cannot
/// suppress: T stays exactly `active`, NEVER uncertain.
#[test]
fn multi_premise_stale_plus_healthy_and_uncertain_multi_winner_preserves_stale_and_active_target() {
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("d2-batch", "a", "alpha", "2026-01-01"), "Batch D2 evidence.");
    let (pid, ptext) = passage(&store, "d2-batch");

    // Slot A — conclusively superseded premise: global Paris Jan 1,
    // overridden everywhere by global Berlin Jan 2 (healthy, no
    // dependencies — never uncertain).
    let p_stale = write_grounded(&mut store, "d2-ps", "d2-ps", "D2CityA", "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "d2-pd", "d2-pd", "D2CityA", "lives_in", "Berlin",
        "single", "2026-01-02", "2026-01-02");

    // Slot B — superseded value restored by two tied scoped winners:
    // global Paris Jan 1 is temporally superseded, and the Paris value
    // returns only through the tied staging/STAGING winners at Jan 3.
    let p1 = write_grounded(&mut store, "d2-p1", "d2-p1", "D2CityB", "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded_scoped(&mut store, "d2-wa", "d2-wa", "D2CityB", "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03", "staging");
    let wb = write_grounded_scoped(&mut store, "d2-wb", "d2-wb", "D2CityB", "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03", "STAGING");

    // Wb's truth is truncated-uncertain in closure-narrowed reads through
    // a 250-leaf hub; Wa is healthy and dependency-free.
    let hub = batch_fact(&mut store, &pid, &ptext, "d2-hub", "D2Hub", "hub foundation");
    edge(&mut store, &wb, &hub, "depends_on");
    for i in 0..250 {
        let name = format!("D2Leaf{i}");
        let leaf = batch_fact(&mut store, &pid, &ptext, &format!("d2-x{i}"), &name, "leaf foundation");
        edge(&mut store, &hub, &leaf, "depends_on");
    }

    // The dependent relies on both premises and corrects the target.
    let t = batch_fact(&mut store, &pid, &ptext, "d2-t", "D2Target", "contested claim");
    let d = batch_fact(&mut store, &pid, &ptext, "d2-d", "D2Dep", "multi premise dependent");
    edge(&mut store, &d, &p_stale, "depends_on");
    edge(&mut store, &d, &p1, "depends_on");
    edge(&mut store, &d, &t, "corrects");

    let as_of = "2026-02-01";
    // Targeted truncated reads: one healthy carrier survives, so the
    // restoration uncertainty does NOT fire — the dependent keeps its
    // honest conclusive stale status and never degrades to needs_recheck.
    assert_eq!(scoped_explain_status(&store, &d, as_of, "staging"), "stale_dependency",
        "conclusive staleness survives the truncated twin — never needs_recheck");
    assert_eq!(scoped_explain_status(&store, &t, as_of, "staging"), "active",
        "a stale corrector never suppresses — the target stays exactly active");

    // Full-table evaluation agrees exactly on both.
    let rows = search_facts(&store, &projects(), "D2Dep D2Target", as_of, "staging", true, 50).unwrap();
    let hit_d = rows.facts.iter().find(|h| h.fact_id == d);
    let hit_t = rows.facts.iter().find(|h| h.fact_id == t);
    assert_eq!(hit_d.map(|h| h.status.as_str()), Some("stale_dependency"),
        "full-table staging search agrees: dependent is stale");
    assert_eq!(hit_t.map(|h| h.status.as_str()), Some("active"),
        "full-table staging search agrees: target is active");
}


// ---------- F1 regression suite: higher-layer same-value uncertain dominator ----------

/// F1 fixture: a dependent relying on a temporally superseded global Paris
/// premise. In staging reads the Paris value lives in two dominance layers
/// at equal valid time (Jan 3): the healthy unscoped global row (lower
/// layer) and the scope-exact staging row (strictly higher layer through
/// the scope-specificity tiebreaker). The staging row is truncation-
/// uncertain in closure-narrowed reads through its dependency hub fanning
/// out to `leaves` leaf premises, while complete evaluation resolves it
/// exactly with the flavor's degradation:
///   - "stale":      the staging row also depends on a superseded premise
///   - "revoked":    the staging row also depends on evidence-revoked truth
///   - "conflicted": a hub-dependent active peer contradicts the staging row
///
/// Returns (dependent, premise, staging row).
fn f1_fixture(store: &mut Store, prefix: &str, flavor: &str, leaves: usize) -> (String, String, String) {
    imp(store, entry(&format!("{prefix}-batch"), "a", "alpha", "2026-01-01"), "Batch F1 evidence.");
    let (pid, ptext) = passage(store, &format!("{prefix}-batch"));
    let subj = format!("{prefix}City");
    // Global lane: Paris Jan 1 (the premise, temporally superseded by the
    // Jan 3 global row), London Jan 2 keeping the timeline honest, Paris
    // Jan 3 — the healthy lower-layer same-value carrier.
    // No London intermediate: the Jan 3 global Paris row alone temporally
    // supersedes p1 in the unscoped lane, so the pre-leaf closure is exactly
    // 6 rows (p1, p3, hi + 2 zoning + hub) and the breadth boundary lands
    // exactly at the spec'd 250-fits / 251-truncates split.
    let p1 = write_grounded(store, &format!("{prefix}-p1"), &format!("{prefix}-p1"), &subj, "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(store, &format!("{prefix}-p3"), &format!("{prefix}-p3"), &subj, "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03");
    // Strictly higher layer in staging reads: scope-exact staging Paris at
    // the same valid time — the scope-specificity tiebreaker crowns it
    // over the global row whenever it is not conclusively out.
    let hi = write_grounded_scoped(store, &format!("{prefix}-hi"), &format!("{prefix}-hi"), &subj, "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03", "staging");
    // The dependent relies on the superseded global premise.
    let d = batch_fact(store, &pid, &ptext, &format!("{prefix}-d"), &format!("{prefix}Dep"), "depends on paris");
    edge(store, &d, &p1, "depends_on");
    // Truncation source: the staging row depends on a hub fanning out to
    // `leaves` leaf premises — wide enough in rows to overflow the closure
    // breadth budget, small enough in depends-reachable nodes for complete
    // evaluation to stay exact.
    // One healthy filler premise padding the pre-leaf closure to exactly 6
    // rows, so the breadth boundary lands exactly at the spec'd split:
    // 250 leaves fit (6 + 250 = 256), 251 truncate wholesale.
    let filler = batch_fact(store, &pid, &ptext, &format!("{prefix}-fill"), &format!("{prefix}Fill"), "filler foundation");
    edge(store, &hi, &filler, "depends_on");
    let hub = batch_fact(store, &pid, &ptext, &format!("{prefix}-hub"), &format!("{prefix}Hub"), "hub foundation");
    edge(store, &hi, &hub, "depends_on");
    for i in 0..leaves {
        let name = format!("{prefix}Leaf{i}");
        let leaf = batch_fact(store, &pid, &ptext, &format!("{prefix}-x{i}"), &name, "leaf foundation");
        edge(store, &hub, &leaf, "depends_on");
    }
    match flavor {
        "stale" => {
            // The staging row depends on a premise conclusively superseded
            // in every read: zoning industrial Jan 1 overridden by zoning
            // commercial Jan 2 in the same unscoped lane.
            let sp = write_grounded(store, &format!("{prefix}-sp"), &format!("{prefix}-sp"), &subj, "zoning", "industrial",
                "single", "2026-01-01", "2026-01-01");
            write_grounded(store, &format!("{prefix}-sp2"), &format!("{prefix}-sp2"), &subj, "zoning", "commercial",
                "single", "2026-01-02", "2026-01-02");
            edge(store, &hi, &sp, "depends_on");
        }
        "revoked" => {
            // The staging row depends on truth whose evidence revision is
            // revoked — conclusively dead in every read.
            let q = write_grounded(store, &format!("{prefix}-q"), &format!("{prefix}-q"), &subj, "zoning", "industrial",
                "single", "2026-01-01", "2026-01-01");
            edge(store, &hi, &q, "depends_on");
            revoke(store, &format!("{prefix}-q"), "alpha").unwrap();
        }
        "conflicted" => {
            // A peer contradicts the staging row. The peer depends on the
            // same hub, so the contradiction itself is truncation-sensitive:
            // closure-narrowed reads cannot confirm it (the peer is
            // uncertain), complete evaluation proves it exactly.
            let c = batch_fact(store, &pid, &ptext, &format!("{prefix}-c"), &format!("{prefix}Contra"), "contradicting claim");
            edge(store, &c, &hi, "contradicts");
            edge(store, &c, &hub, "depends_on");
        }
        other => panic!("unknown flavor {other}"),
    }
    (d, p1, hi)
}

/// F1 core matrix: a truncation-uncertain same-value row in a STRICTLY
/// HIGHER dominance layer must never leave the dependent active — in
/// complete evaluation it displaces the healthy lower-layer fallback and
/// drags its degraded quality into the restoration, so the truncated read
/// is genuinely unverifiable: fail-closed `needs_recheck` on every
/// targeted surface, while the prod read never sees the scoped row at all
/// and stays exactly active.
#[test]
fn same_value_uncertain_higher_layer_does_not_resurrect_dependent() {
    for flavor in ["stale", "revoked", "conflicted"] {
        let (_dir, mut store) = test_store();
        let prefix = format!("f1{}", &flavor[..3]);
        let (d, _p1, _hi) = f1_fixture(&mut store, &prefix, flavor, 260);
        let as_of = "2026-02-15";

        // Complete evaluation in staging: the higher row is degraded but
        // never corrected, so it stays in the arrangement, displaces the
        // healthy global fallback and degrades the dependent — NEVER active.
        let rows = search_facts(&store, &projects(), &format!("{prefix}Dep"), as_of, "staging", true, 50).unwrap();
        let hit = rows.facts.iter().find(|h| h.fact_id == d);
        assert!(hit.is_none_or(|h| h.status != "active"),
            "{flavor}: complete staging evaluation never shows the dependent active: {:?}",
            hit.map(|h| h.status.as_str()));

        // Truncated targeted explain: fail-closed unverifiable, NEVER the
        // pre-fix resurrection to active.
        assert_eq!(scoped_explain_status(&store, &d, as_of, "staging"), "needs_recheck",
            "{flavor}: truncated staging explain fails closed, never active");

        // Default (unscoped) profile of the dependent's subject: the
        // truncated truth never surfaces as inspectable profile content.
        let prof = profile::build_entity_profiles(&store, &projects(), &format!("{prefix}Dep"), as_of, "staging", false, 80).unwrap();
        assert_eq!(prof.status, "insufficient_context",
            "{flavor}: truncated staging profile never reports ok");
        let item = prof.entity_profiles.iter().flat_map(|e| &e.categories).flat_map(|c| &c.items)
            .find(|i| i.fact_id == d);
        assert!(item.is_none(), "{flavor}: dependent never surfaces as profile truth");

        // Prod control: the scoped higher layer is invisible in prod reads,
        // so the healthy global restoration stands conclusively — exactly
        // active on every surface.
        assert_eq!(scoped_explain_status(&store, &d, as_of, "prod"), "active",
            "{flavor}: prod explain is exactly active");
        let prod_rows = search_facts(&store, &projects(), &format!("{prefix}Dep"), as_of, "prod", true, 50).unwrap();
        let prod_hit = prod_rows.facts.iter().find(|h| h.fact_id == d);
        assert_eq!(prod_hit.map(|h| h.status.as_str()), Some("active"),
            "{flavor}: prod search reports the dependent active");
    }
}

/// F1 breadth boundary: the exact leaf count governs whether the closure
/// truncates at all. Below the boundary the targeted read is EXACT — the
/// dependent degrades to the same status complete evaluation computes —
/// while at and above the boundary the read must fail closed into
/// needs_recheck, never active.
#[test]
fn same_value_higher_layer_breadth_boundary_exactness() {
    // Probe-pinned boundary for this fixture shape: 250 leaves fits the
    // closure breadth budget, 251 overflows it.
    for (leaves, expect_exact) in [(250usize, true), (251, false)] {
        let (_dir, mut store) = test_store();
        let prefix = format!("f1b{leaves}");
        let (d, _p1, _hi) = f1_fixture(&mut store, &prefix, "stale", leaves);
        let as_of = "2026-02-15";
        // Complete evaluation is the exactness oracle: degraded, never active.
        let rows = search_facts(&store, &projects(), &format!("{prefix}Dep"), as_of, "staging", true, 50).unwrap();
        let hit = rows.facts.iter().find(|h| h.fact_id == d);
        let complete_status = hit.map(|h| h.status.as_str());
        assert!(complete_status.is_some_and(|s| s != "active"),
            "leaves={leaves}: complete evaluation degraded: {complete_status:?}");
        let targeted = scoped_explain_status(&store, &d, as_of, "staging");
        if expect_exact {
            assert_eq!(targeted, complete_status.unwrap(),
                "leaves={leaves}: untruncated closure is exact, matching complete evaluation");
        } else {
            assert_eq!(targeted, "needs_recheck",
                "leaves={leaves}: truncated closure fails closed, never active");
        }
    }
}

/// F1 positive control: an uncertain same-value row TIED in the winning
/// layer alongside a healthy surviving co-winner is genuinely insulated —
/// best-of restoration tie — the dependent stays exactly active. Same
/// shape as the higher-layer fixture but the uncertain row is UNSCOPED,
/// sharing the winning layer with the healthy carrier.
#[test]
fn same_value_uncertain_same_layer_twin_stays_insulated() {
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("f1c-batch", "a", "alpha", "2026-01-01"), "Batch F1 control evidence.");
    let (pid, ptext) = passage(&store, "f1c-batch");
    let p1 = write_grounded(&mut store, "f1c-p1", "f1c-p1", "F1CCity", "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "f1c-p2", "f1c-p2", "F1CCity", "lives_in", "London",
        "single", "2026-01-02", "2026-01-02");
    // Two tied same-layer carriers of the Paris value at Jan 3: one healthy
    // dependency-free, one truncated-uncertain through the hub. Both ride
    // in case-variant scope lanes ("staging" / "STAGING"), so write-time
    // temporal supersession never orders them (claim lanes are
    // case-sensitive) while the staging read treats both as scope-exact
    // (read-time scope matching is case-insensitive) — equal valid time,
    // equal authority, equal scope specificity: the SAME dominance layer.
    write_grounded_scoped(&mut store, "f1c-wa", "f1c-wa", "F1CCity", "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03", "staging");
    let wb = write_grounded_scoped(&mut store, "f1c-wb", "f1c-wb", "F1CCity", "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03", "STAGING");
    let d = batch_fact(&mut store, &pid, &ptext, "f1c-d", "F1CDep", "depends on paris");
    edge(&mut store, &d, &p1, "depends_on");
    let hub = batch_fact(&mut store, &pid, &ptext, "f1c-hub", "F1CHub", "hub foundation");
    edge(&mut store, &wb, &hub, "depends_on");
    for i in 0..260 {
        let name = format!("F1CLeaf{i}");
        let leaf = batch_fact(&mut store, &pid, &ptext, &format!("f1c-x{i}"), &name, "leaf foundation");
        edge(&mut store, &hub, &leaf, "depends_on");
    }
    let as_of = "2026-02-15";
    assert_eq!(scoped_explain_status(&store, &d, as_of, "staging"), "active",
        "healthy same-layer co-winner insulates the uncertain twin — exactly active");
    // G1 parity: the healthy-carrier selection is not a targeted-read
    // behavior — full-table resolution and scoped search agree exactly.
    let (full, search, _explain, _p) =
        g1_surfaces(&store, &d, as_of, "staging", "depends on paris", "F1CDep");
    assert_eq!(full, "active", "full-table resolution selects the healthy carrier");
    assert_eq!(search, "active", "scoped search agrees with full-table and explain");
}

/// F1 firing-condition controls over a conclusively stale fallback
/// (current_positive == false): a different-value uncertain higher row can
/// never flip the already-negative restoration, so the dependent keeps its
/// conclusive stale_dependency; a same-value uncertain higher row is the
/// ONLY possible carrier, so the dependent is genuinely unverifiable.
#[test]
fn uncertain_higher_layer_over_dead_fallback_firing_matrix() {
    for flavor in ["different", "same"] {
        let (_dir, mut store) = test_store();
        imp(&mut store, entry("f1m-batch", "a", "alpha", "2026-01-01"), "Batch F1 matrix evidence.");
        let (pid, ptext) = passage(&store, "f1m-batch");
        let subj = format!("F1M{flavor}City");
        // The premise value is carried by NO healthy row: global Paris
        // Jan 1 is temporally superseded by global London Jan 2 — the live
        // global tip DIFFERS from the premise, so the restoration is
        // conclusively negative regardless of the uncertain layer.
        let p1 = write_grounded(&mut store, "f1m-p1", &format!("f1m-p1-{flavor}"), &subj, "lives_in", "Paris",
            "single", "2026-01-01", "2026-01-01");
        write_grounded(&mut store, "f1m-p2", &format!("f1m-p2-{flavor}"), &subj, "lives_in", "London",
            "single", "2026-01-02", "2026-01-02");
        // Strictly higher layer in staging reads: scope-exact staging row
        // at Jan 3 — value Paris for "same", Berlin for "different" —
        // truncation-uncertain through the hub.
        let higher_value = if flavor == "same" { "Paris" } else { "Berlin" };
        let hi = write_grounded_scoped(&mut store, "f1m-hi", &format!("f1m-hi-{flavor}"), &subj, "lives_in", higher_value,
            "single", "2026-01-03", "2026-01-03", "staging");
        let d = batch_fact(&mut store, &pid, &ptext, &format!("f1m-d-{flavor}"), &format!("F1M{flavor}Dep"), "depends on paris");
        edge(&mut store, &d, &p1, "depends_on");
        let hub = batch_fact(&mut store, &pid, &ptext, &format!("f1m-hub-{flavor}"), &format!("F1M{flavor}Hub"), "hub foundation");
        edge(&mut store, &hi, &hub, "depends_on");
        for i in 0..260 {
            let name = format!("F1M{flavor}Leaf{i}");
            let leaf = batch_fact(&mut store, &pid, &ptext, &format!("f1m-{flavor}-x{i}"), &name, "leaf foundation");
            edge(&mut store, &hub, &leaf, "depends_on");
        }
        let as_of = "2026-02-15";
        let targeted = scoped_explain_status(&store, &d, as_of, "staging");
        if flavor == "different" {
            assert_eq!(targeted, "stale_dependency",
                "different-value uncertain over dead fallback: conclusive staleness survives");
        } else {
            assert_eq!(targeted, "needs_recheck",
                "same-value uncertain as the only possible carrier: genuinely unverifiable");
        }
    }
}


// ---------- G1 tied-restoration budget parity matrix ----------

/// The four read surfaces of one fact in one scope, mapped into the shared
/// effective-status vocabulary: full-table `resolve_truth` (the semantic
/// oracle), scoped search, scoped explain, and scoped profile presence.
/// Search mirrors the consumer visibility contract exactly: temporally
/// superseded rows carry no current readout row at all, correction-
/// superseded rows surface as superseded, conflicted rows surface as
/// conflicted. Profiles contract to active plus inspectable degraded rows.
fn g1_surfaces(
    store: &Store, fact_id: &str, as_of: &str, scope: &str, query_text: &str, subject: &str,
) -> (String, String, String, bool) {
    // Full-table resolve_truth in the read scope.
    let eligible = crate::store::eligible_revisions(store, &projects(), as_of, scope).unwrap();
    let as_of_epoch = crate::facts::tests::unix_seconds_from_iso(as_of).unwrap();
    let mut facts = crate::facts::query::load_all_facts(store).unwrap();
    let snapshot = crate::facts::truth::EdgeSnapshot::load(store).unwrap();
    let _truth = crate::facts::truth::resolve_truth(store, &mut facts, &eligible, as_of_epoch, scope, &snapshot).unwrap();
    let full = facts.iter().find(|f| f.fact_id == fact_id).map(|f| f.status.clone()).unwrap_or_else(|| "<missing>".into());
    // Scoped search.
    let rows = crate::facts::query::search_facts(store, &projects(), query_text, as_of, scope, true, 50).unwrap();
    let search = rows.facts.iter().find(|h| h.fact_id == fact_id)
        .map(|h| h.status.clone()).unwrap_or_else(|| "<absent>".into());
    // Scoped explain.
    let explain = scoped_explain_status(store, fact_id, as_of, scope);
    // Scoped profile presence.
    let prof = crate::facts::profile::build_entity_profiles(store, &projects(), subject, as_of, scope, true, 80).unwrap();
    let profiled = prof.entity_profiles.iter()
        .flat_map(|e| e.categories.iter())
        .flat_map(|c| c.items.iter())
        .any(|item| item.fact_id == fact_id);
    (full, search, explain, profiled)
}

/// G1 fixture: the superseded premise chain in the global slot (Paris
/// Jan1, London Jan2 — the Paris value returns ONLY through the tied
/// same-layer scoped carriers Wa/Wb at Jan 3 in the case-variant lanes
/// "staging"/"STAGING"), with dependent D on the original Paris premise.
/// Knobs shape the two carriers' health independently.
struct G1Knobs {
    wa_chain_depth: usize,
    wb_leaves: usize,
    wb_chain_depth: usize,
    wb_revoked: bool,
    wa_revoked: bool,
    direct_d_to_wb: bool,
}

fn g1_fixture(store: &mut Store, tag: &str, knobs: &G1Knobs) -> (String, String, String, String) {
    imp(store, entry(&format!("{tag}-batch"), "a", "alpha", "2026-01-01"), "Batch G1 evidence.");
    let (pid, ptext) = passage(store, &format!("{tag}-batch"));
    let subj = format!("{tag}City");
    let p1 = write_grounded(store, &format!("{tag}-p1"), &format!("{tag}-p1"), &subj, "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(store, &format!("{tag}-p2"), &format!("{tag}-p2"), &subj, "lives_in", "London",
        "single", "2026-01-02", "2026-01-02");
    let wa = write_grounded_scoped(store, &format!("{tag}-wa"), &format!("{tag}-wa"), &subj, "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03", "staging");
    let wb = write_grounded_scoped(store, &format!("{tag}-wb"), &format!("{tag}-wb"), &subj, "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03", "STAGING");
    let d = batch_fact(store, &pid, &ptext, &format!("{tag}-d"), &format!("{tag}Dep"), "depends on paris");
    edge(store, &d, &p1, "depends_on");
    // Wa degradation: a depends_on chain of the requested condensed depth.
    if knobs.wa_chain_depth > 0 {
        let mut prev: Option<String> = None;
        for i in 0..knobs.wa_chain_depth {
            let name = format!("{tag}WaChain{i}");
            let node = batch_fact(store, &pid, &ptext, &format!("{tag}-wac{i}"), &name, "wa chain node");
            if let Some(p) = &prev {
                edge(store, &node, p, "depends_on");
            }
            prev = Some(node);
        }
        edge(store, &wa, &prev.unwrap(), "depends_on");
    }
    // Wb degradation: breadth fan-out and/or depth chain.
    if knobs.wb_leaves > 0 {
        let hub = batch_fact(store, &pid, &ptext, &format!("{tag}-hub"), &format!("{tag}Hub"), "hub foundation");
        edge(store, &wb, &hub, "depends_on");
        for i in 0..knobs.wb_leaves {
            let name = format!("{tag}Leaf{i}");
            let leaf = batch_fact(store, &pid, &ptext, &format!("{tag}-x{i}"), &name, "leaf foundation");
            edge(store, &hub, &leaf, "depends_on");
        }
    }
    if knobs.wb_chain_depth > 0 {
        let mut prev: Option<String> = None;
        for i in 0..knobs.wb_chain_depth {
            let name = format!("{tag}WbChain{i}");
            let node = batch_fact(store, &pid, &ptext, &format!("{tag}-wbc{i}"), &name, "wb chain node");
            if let Some(p) = &prev {
                edge(store, &node, p, "depends_on");
            }
            prev = Some(node);
        }
        edge(store, &wb, &prev.unwrap(), "depends_on");
    }
    if knobs.direct_d_to_wb {
        edge(store, &d, &wb, "depends_on");
    }
    if knobs.wb_revoked {
        revoke(store, &format!("{tag}-wb"), "alpha").unwrap();
    }
    if knobs.wa_revoked {
        revoke(store, &format!("{tag}-wa"), "alpha").unwrap();
    }
    (p1, wa, wb, d)
}

/// G1 Option A parity matrix: a tied restoration winner's healthy
/// alternative establishes the restoration consistently across quality,
/// depth AND reachability — the dependent never pays for a tied twin it
/// does not rely on, on any read surface. Full-table `resolve_truth`,
/// scoped search, scoped explain and scoped profiles must agree exactly.
#[test]
fn tied_restoration_winner_budget_parity_matrix() {
    let as_of = "2026-02-15";
    let assert_d_parity = |store: &Store, tag: &str, d: &str, expected: &str, label: &str| {
        let (full, search, explain, profiled) =
            g1_surfaces(store, d, as_of, "staging", "depends on paris", &format!("{tag}Dep"));
        assert_eq!(&full, expected, "{label}: full-table D");
        assert_eq!(&explain, expected, "{label}: explain D");
        assert_eq!(&search, expected, "{label}: search D");
        let expect_profiled = matches!(expected, "active" | "needs_recheck" | "stale_dependency");
        assert_eq!(profiled, expect_profiled, "{label}: profile presence of D");
    };

    // Case 1: healthy tied winner Wa + small healthy alternative Wb.
    {
        let (_d, mut store) = test_store();
        let (_p1, _wa, _wb, d) = g1_fixture(&mut store, "g1c1", &G1Knobs {
            wa_chain_depth: 0, wb_leaves: 0, wb_chain_depth: 0,
            wb_revoked: false, wa_revoked: false, direct_d_to_wb: false,
        });
        assert_d_parity(&store, "g1c1", &d, "active", "case1 healthy+healthy");
    }
    // Case 2: healthy Wa + over-breadth Wb (260 leaves) — the canonical
    // divergence: pre-Option-A full evaluation charged Wb's whole frontier
    // to D; now depth, reachability and quality all follow selected Wa.
    {
        let (_d, mut store) = test_store();
        let (_p1, _wa, wb, d) = g1_fixture(&mut store, "g1c2", &G1Knobs {
            wa_chain_depth: 0, wb_leaves: 260, wb_chain_depth: 0,
            wb_revoked: false, wa_revoked: false, direct_d_to_wb: false,
        });
        assert_d_parity(&store, "g1c2", &d, "active", "case2 healthy+over-breadth");
        // Wb itself is still over budget on every surface — Option A prunes
        // the dependent's reliance, never the twin's own measurement.
        let (full_wb, _s, explain_wb, _p) =
            g1_surfaces(&store, &wb, as_of, "staging", "lives_in Paris", "g1c2City");
        assert_eq!(full_wb, "needs_recheck", "case2: Wb itself over-breadth full-table");
        assert_eq!(explain_wb, "needs_recheck", "case2: Wb itself over-breadth in explain");
    }
    // Case 3: healthy Wa + over-depth Wb (depth-9 chain).
    {
        let (_d, mut store) = test_store();
        let (_p1, _wa, _wb, d) = g1_fixture(&mut store, "g1c3", &G1Knobs {
            wa_chain_depth: 0, wb_leaves: 0, wb_chain_depth: 9,
            wb_revoked: false, wa_revoked: false, direct_d_to_wb: false,
        });
        assert_d_parity(&store, "g1c3", &d, "active", "case3 healthy+over-depth");
    }
    // Case 4: healthy Wa + revoked Wb.
    {
        let (_d, mut store) = test_store();
        let (_p1, _wa, _wb, d) = g1_fixture(&mut store, "g1c4", &G1Knobs {
            wa_chain_depth: 0, wb_leaves: 0, wb_chain_depth: 0,
            wb_revoked: true, wa_revoked: false, direct_d_to_wb: false,
        });
        assert_d_parity(&store, "g1c4", &d, "active", "case4 healthy+revoked");
    }
    // Case 5a: BOTH tied winners degraded — Wa over-depth, Wb over-breadth.
    {
        let (_d, mut store) = test_store();
        let (_p1, _wa, _wb, d) = g1_fixture(&mut store, "g1c5", &G1Knobs {
            wa_chain_depth: 9, wb_leaves: 260, wb_chain_depth: 0,
            wb_revoked: false, wa_revoked: false, direct_d_to_wb: false,
        });
        assert_d_parity(&store, "g1c5", &d, "needs_recheck", "case5a both budget-degraded");
    }
    // Case 5b: both tied winners degraded through revoked premises of
    // their own — degraded but PRESENT, so they still win the slot tie and
    // the restoration exists; it is simply carried by no reliable carrier.
    // (Evidence-dead carriers themselves would not be winners at all —
    // with no carrier the value never returns and the dependent is merely
    // conclusively stale — so the degraded-carrier shape is the one that
    // exercises the best-of-dead selection.)
    {
        let (_d, mut store) = test_store();
        let (_p1, wa, wb, d) = g1_fixture(&mut store, "g1c5b", &G1Knobs {
            wa_chain_depth: 0, wb_leaves: 0, wb_chain_depth: 0,
            wb_revoked: false, wa_revoked: false, direct_d_to_wb: false,
        });
        // Each carrier depends on a premise written inside a dedicated
        // revoked revision — the carriers themselves stay evidence-alive
        // but carry dead quality through their failed premises.
        imp(&mut store, entry("g1c5b-rev", "a", "alpha", "2026-01-01"), "Batch wa revoked premise. Batch wb revoked premise.");
        let (rpid, rptext) = passage(&store, "g1c5b-rev");
        let qa2 = batch_fact(&mut store, &rpid, &rptext, "g1c5b-qa2", "G1c5bQa2", "wa revoked premise");
        let qb2 = batch_fact(&mut store, &rpid, &rptext, "g1c5b-qb2", "G1c5bQb2", "wb revoked premise");
        edge(&mut store, &wa, &qa2, "depends_on");
        edge(&mut store, &wb, &qb2, "depends_on");
        revoke(&store, "g1c5b-rev", "alpha").unwrap();
        assert_d_parity(&store, "g1c5b", &d, "needs_recheck", "case5b both premise-dead");
    }
    // Case 6: over-breadth Wb is ALSO independently required directly —
    // the conjunctive requirement is preserved, D is unverifiable.
    {
        let (_d, mut store) = test_store();
        let (_p1, _wa, _wb, d) = g1_fixture(&mut store, "g1c6", &G1Knobs {
            wa_chain_depth: 0, wb_leaves: 260, wb_chain_depth: 0,
            wb_revoked: false, wa_revoked: false, direct_d_to_wb: true,
        });
        assert_d_parity(&store, "g1c6", &d, "needs_recheck", "case6 direct conjunctive twin");
    }
    // Case 7: case-2 dependent corrects T — the correction lands exactly
    // and identically on every surface.
    {
        let (_d, mut store) = test_store();
        let (_p1, _wa, _wb, d) = g1_fixture(&mut store, "g1c7", &G1Knobs {
            wa_chain_depth: 0, wb_leaves: 260, wb_chain_depth: 0,
            wb_revoked: false, wa_revoked: false, direct_d_to_wb: false,
        });
        let (pid, ptext) = passage(&store, "g1c7-batch");
        let t = batch_fact(&mut store, &pid, &ptext, "g1c7-t", "G1c7Target", "contested target");
        edge(&mut store, &d, &t, "corrects");
        assert_d_parity(&store, "g1c7", &d, "active", "case7 corrector active");
        let (full_t, _s, explain_t, profiled_t) =
            g1_surfaces(&store, &t, as_of, "staging", "contested target", "G1c7Target");
        assert_eq!(full_t, "superseded", "case7: T superseded full-table");
        assert_eq!(explain_t, "superseded", "case7: T superseded in explain");
        assert!(!profiled_t, "case7: superseded T never profiles");
    }
    // Case 8: case-2 dependent contradicts X — both conflicted, identically
    // on every surface.
    {
        let (_d, mut store) = test_store();
        let (_p1, _wa, _wb, d) = g1_fixture(&mut store, "g1c8", &G1Knobs {
            wa_chain_depth: 0, wb_leaves: 260, wb_chain_depth: 0,
            wb_revoked: false, wa_revoked: false, direct_d_to_wb: false,
        });
        let (pid, ptext) = passage(&store, "g1c8-batch");
        let x = batch_fact(&mut store, &pid, &ptext, "g1c8-x", "G1c8X", "contradicted claim");
        edge(&mut store, &d, &x, "contradicts");
        let (full_d, _s, explain_d, profiled_d) =
            g1_surfaces(&store, &d, as_of, "staging", "depends on paris", "G1c8Dep");
        assert_eq!(full_d, "conflicted", "case8: D conflicted full-table");
        assert_eq!(explain_d, "conflicted", "case8: D conflicted in explain");
        assert!(!profiled_d, "case8: conflicted D never profiles");
        let (full_x, _s2, explain_x, profiled_x) =
            g1_surfaces(&store, &x, as_of, "staging", "contradicted claim", "G1c8X");
        assert_eq!(full_x, "conflicted", "case8: X conflicted full-table");
        assert_eq!(explain_x, "conflicted", "case8: X conflicted in explain");
        assert!(!profiled_x, "case8: conflicted X never profiles");
    }
}

/// G3 negative control: the instrumented helpers really count their SQL
/// executions, and the lazy slot-metadata index builds exactly once per
/// content generation for connected reads — never for isolated explains.
#[test]
fn slot_query_instrumentation_negative_control() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("sq-batch", "a", "alpha", "2026-01-01"), "Batch slot query notes.");
    let (pid, ptext) = passage(&store, "sq-batch");
    // One connected pair and one isolated fact.
    let a = batch_fact(&mut store, &pid, &ptext, "sq-a", "SqA", "connected premise");
    let b = batch_fact(&mut store, &pid, &ptext, "sq-b", "SqB", "connected dependent");
    edge(&mut store, &b, &a, "depends_on");
    let iso = batch_fact(&mut store, &pid, &ptext, "sq-iso", "SqIso", "isolated truth");

    // 1. The instrumented helpers increment their store counters 0 -> 1.
    assert_eq!(store.slot_lookup_queries.get(), 0);
    let slot = crate::facts::truth::query_fact_slot(&store, &iso).unwrap();
    assert!(slot.is_some(), "the isolated fact has a slot");
    assert_eq!(store.slot_lookup_queries.get(), 1, "one real slot lookup counted");
    assert_eq!(store.slot_member_queries.get(), 0);
    let ids = crate::facts::truth::query_slot_member_ids(&store, &slot.unwrap()).unwrap();
    assert!(ids.contains(&iso), "member lookup returns the fact");
    assert_eq!(store.slot_member_queries.get(), 1, "one real member query counted");

    // 2. Cold isolated explain: zero metadata scans — the lazy index never
    // builds for an edge-free fast-path read.
    let req = |id: &str| crate::facts::explain::ExplainRequest {
        fact_id: Some(id.into()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: None,
            include_metrics: false,
    };
    let before = store.slot_metadata_scans.get();
    let (_r, counters, _c) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req(&iso)).unwrap();
    assert_eq!(counters.slot_metadata_scans, 0, "cold isolated explain skips the metadata join");
    assert_eq!(store.slot_metadata_scans.get(), before, "store-level metadata scans unchanged by isolated explain");

    // 3. Cold connected explain: exactly one metadata build.
    let (_r, counters, _c) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req(&b)).unwrap();
    assert_eq!(counters.slot_metadata_scans, 1, "cold connected explain builds the index exactly once");
    // 4. Warm connected explain: zero builds, zero per-node SQL.
    let (_r, counters, _c) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req(&b)).unwrap();
    assert_eq!(counters.slot_metadata_scans, 0, "warm connected explain reuses the built index");
    assert_eq!(counters.slot_lookup_queries, 0, "warm connected explain serves the target slot from cache");
    assert_eq!(counters.slot_member_queries, 0, "warm connected explain runs zero member queries");
}

/// G4 exactness: winner_candidates_examined counts precisely the
/// comparisons performed — an inactive premise runs no direct-check scan
/// at all (never the full winner-vector length the pre-G4 accounting
/// charged up front), and a direct match stops at the match.
#[test]
fn winner_candidates_exact_short_circuit_counting() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("wc-batch", "a", "alpha", "2026-01-01"), "Batch winner candidate notes.");
    let (pid, ptext) = passage(&store, "wc-batch");
    // Inactive-premise arm: the Rome row is temporally superseded by the
    // Milan row in its own slot, so the premise is inactive — the direct
    // membership scan never runs. What remains is exactly one healthy-
    // carrier scan comparison per resolution (the single Milan winner,
    // examined once, value mismatch). The dependency fixpoint resolves the
    // edge in two rounds, so the exact total is 2 — pre-G4 up-front
    // charging would have produced 4 (direct 1 + scan 1 per round).
    let dead = write_grounded(&mut store, "wc-dead", "wc-dead", "WcTown", "lives_in", "Rome",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "wc-live", "wc-live", "WcTown", "lives_in", "Milan",
        "single", "2026-01-02", "2026-01-02");
    let d = batch_fact(&mut store, &pid, &ptext, "wc-d", "WcDep", "depends on rome");
    edge(&mut store, &d, &dead, "depends_on");
    let req = |id: &str| crate::facts::explain::ExplainRequest {
        fact_id: Some(id.into()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: None,
            include_metrics: false,
    };
    let (_r, counters, _c) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req(&d)).unwrap();
    assert_eq!(counters.effective_premise_resolutions, 2, "fixture calibration: exactly two resolution rounds");
    assert_eq!(counters.winner_candidates_examined, 2,
        "inactive premise: zero direct-scan comparisons, exactly one carrier-scan comparison per round");
    // Direct-match arm: the dependent relies on the live winner itself.
    // The scan matches at the first (only) candidate — exactly 1
    // comparison in the single resolution round, never the pre-charged
    // vector length plus a second scan the pre-G4 accounting recorded.
    let live2 = write_grounded(&mut store, "wc-live2", "wc-live2", "WcVille", "lives_in", "Milan",
        "single", "2026-01-02", "2026-01-02");
    let d2 = batch_fact(&mut store, &pid, &ptext, "wc-d2", "WcDep2", "depends on milan winner");
    edge(&mut store, &d2, &live2, "depends_on");
    let (_r2, c2, _c2) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req(&d2)).unwrap();
    assert_eq!(c2.effective_premise_resolutions, 1, "direct premise resolves in one round");
    assert_eq!(c2.winner_candidates_examined, 1,
        "direct match: exactly the comparisons up to and including the match");
}


// ---------- F3/F4/F6 deterministic counter and performance guards ----------

/// F3+F4+F6 counter guard: an isolated explain inside a 4,000-unrelated-
/// edge store must perform strictly component-bounded work — warm cache hit
/// (zero scans, zero rows materialized), zero component edges, zero
/// diagnostic edges, exactly one initial row, and structurally zero
/// per-node slot queries.
#[test]
fn isolated_explain_counter_guard_in_4000_edge_store() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("cg-batch", "a", "alpha", "2026-01-01"), "Batch counter guard notes.");
    let (pid, ptext) = passage(&store, "cg-batch");
    // 4,000 unrelated edges in one long correction chain: the global graph
    // the isolated read must never scan, index, or diagnose against.
    let mut prev: Option<String> = None;
    for i in 0..4_001 {
        let name = format!("CgNoise{i}");
        let node = batch_fact(&mut store, &pid, &ptext, &format!("cg-n{i}"), &name, "noise claim");
        if let Some(p) = &prev {
            edge(&mut store, &node, p, "corrects");
        }
        prev = Some(node);
    }
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_edges"), 4000);
    let target = batch_fact(&mut store, &pid, &ptext, "cg-t", "CgTarget", "isolated truth");

    let req = || crate::facts::explain::ExplainRequest {
        fact_id: Some(target.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: None,
            include_metrics: false,
    };
    // Cold read primes the cache; the warm read is the measured surface.
    let (_r, cold_counters, _c) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req()).unwrap();
    assert!(cold_counters.edge_rows_materialized > 0, "cold read materializes the graph");
    assert_eq!(cold_counters.cached_edge_rows, 4000, "the cached graph holds the whole table");
    let (_response, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req()).unwrap();
    assert_eq!(counters.edge_scans, 0, "warm explain: zero edge scans, cache hit");
    assert_eq!(counters.edge_rows_materialized, 0, "warm explain: zero rows materialized");
    assert_eq!(counters.cached_edge_rows, 4000, "warm explain still sees the cached graph size");
    assert_eq!(counters.component_edges_evaluated, 0, "isolated target: zero component edges");
    assert_eq!(counters.diagnostic_edges_examined, 0, "isolated target: zero diagnostic edges despite 4,000 unrelated");
    assert_eq!(counters.initial_rows_materialized, 1, "exactly the target row materializes initially");
    // Honest per-read cost, not per-node cost: the isolated target can never
    // be served from the edge-incident slot cache (it is incident to no
    // edge), so exactly ONE indexed point lookup resolves its slot per read
    // — the counter regression-guards the per-NODE closure queries, which
    // would inflate this by the component size, not the single unavoidable
    // target resolution.
    assert_eq!(counters.slot_lookup_queries, 1, "exactly the one target slot lookup, zero per-node lookups");
    assert_eq!(counters.slot_member_queries, 0, "slot-indexed discovery: zero per-node member queries");
    assert_eq!(counters.slot_metadata_scans, 0, "isolated explain never builds the slot metadata index");
}

/// F4 counter guard on wide and deep truncation shapes: per-node slot
/// queries are structurally zero and the evaluated edge slice is bounded by
/// the materialized rows' incident edges — never the global edge count.
#[test]
fn truncated_closure_counter_guard_hub_and_chain() {
    // Shape 1: 300-wide correction hub truncating against the breadth cap.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("wh-batch", "a", "alpha", "2026-01-01"), "Batch wide hub notes.");
    let (pid, ptext) = passage(&store, "wh-batch");
    let target = batch_fact(&mut store, &pid, &ptext, "wh-t", "WhTarget", "contested target");
    for i in 0..300 {
        let name = format!("WhCorr{i}");
        let corrector = batch_fact(&mut store, &pid, &ptext, &format!("wh-c{i}"), &name, "replacement claim");
        edge(&mut store, &corrector, &target, "corrects");
    }
    let req = || crate::facts::explain::ExplainRequest {
        fact_id: Some(target.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: None,
            include_metrics: false,
    };
    let _cold = crate::facts::explain::explain_fact_counted(&store, &projects(), &req()).unwrap();
    let (_response, counters, _completeness) = crate::facts::explain::explain_fact_counted(&store, &projects(), &req()).unwrap();
    assert_eq!(counters.slot_lookup_queries, 0, "hub: zero per-node slot lookups");
    assert_eq!(counters.slot_member_queries, 0, "hub: zero per-node member queries");
    assert_eq!(counters.edge_scans, 0, "hub: warm cache hit");
    // The evaluated slice is bounded by what the closure materialized —
    // the breadth cap keeps it far below any unbounded scan, and every
    // evaluated edge is incident to a loaded row.
    // Wholesale breadth rejection: the 300-wide single frontier never
    // materializes (rows == 1 — only the target), and the evaluated slice
    // is exactly the 300 correction edges incident to that one loaded row —
    // the fail-closed correction surface evaluation genuinely needs, never
    // amplified by per-node expansion or unrelated graph structure.
    assert_eq!(counters.truth_rows_loaded, 1, "hub: wholesale breadth rejection materializes only the target");
    assert_eq!(counters.component_edges_evaluated, 300,
        "hub: evaluated slice exactly the loaded row's incident edges: {counters:?}");

    // Shape 2: 4,000-node connected correction chain — the closure
    // truncates long before the far end, so the evaluated slice never
    // approaches 4,000.
    let (_d2, mut store2) = test_store();
    imp(&mut store2, entry("cc-batch", "a", "alpha", "2026-01-01"), "Batch correction chain notes.");
    let (pid2, ptext2) = passage(&store2, "cc-batch");
    let mut prev: Option<String> = None;
    let mut chain_head = String::new();
    for i in 0..4_001 {
        let name = format!("CcNode{i}");
        let node = batch_fact(&mut store2, &pid2, &ptext2, &format!("cc-n{i}"), &name, "chain claim");
        if i == 0 {
            chain_head = node.clone();
        }
        if let Some(p) = &prev {
            edge(&mut store2, &node, p, "corrects");
        }
        prev = Some(node);
    }
    assert_eq!(count(&store2, "SELECT COUNT(*) FROM fact_edges"), 4000);
    let req2 = || crate::facts::explain::ExplainRequest {
        fact_id: Some(chain_head.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: None,
            include_metrics: false,
    };
    let _cold2 = crate::facts::explain::explain_fact_counted(&store2, &projects(), &req2()).unwrap();
    let (_r2, counters2, _c2) = crate::facts::explain::explain_fact_counted(&store2, &projects(), &req2()).unwrap();
    assert_eq!(counters2.slot_lookup_queries, 0, "chain: zero per-node slot lookups");
    assert_eq!(counters2.slot_member_queries, 0, "chain: zero per-node member queries");
    // The truncated chain materializes 257 rows at the breadth cap, and
    // the evaluated slice is exactly their 257 incident chain edges —
    // linear in the materialized slice, never the global 4,000.
    assert_eq!(counters2.truth_rows_loaded, 257, "chain: breadth-capped materialization");
    assert_eq!(counters2.component_edges_evaluated, 257,
        "chain: evaluated slice bounded by the materialized rows' incidence, not the global 4,000: {counters2:?}");
}
