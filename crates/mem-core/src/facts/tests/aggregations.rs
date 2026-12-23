//! M4-C end-to-end aggregation tests: truth isolation is proven against the
//! REAL write+resolve+query pipeline — never against the assembly function
//! in isolation. The oracle-free parity pattern: a poisoned store (retracted,
//! foreign, future, wrong-scope, corrected or broken-support facts present)
//! must produce the byte-identical aggregation report of the clean baseline
//! store where those facts were never written.

use super::*;

fn training_spec(key: &str, object: &str, valid_from: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "trained_for".into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "multi".into(),
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "test".into(), tags: Vec::new(),
        fact_semantics: "episode".into(), supports, support_groups: vec![],
    }
}

fn query_aggregations(store: &Store, as_of: &str) -> crate::facts::aggregate::AdvisoryAggregationReport {
    query_aggregations_scoped(store, as_of, "")
}

fn query_aggregations_scoped(store: &Store, as_of: &str, scope: &str) -> crate::facts::aggregate::AdvisoryAggregationReport {
    fact_search_snapshot(store, &projects(), "Alice trained_for", as_of, scope, false)
        .unwrap()
        .rank_with_options(10, true)
        .unwrap()
        .aggregations
        .expect("opt-in aggregations present")
}

fn seed_two_episodes(store: &mut Store) {
    imp(store, entry("r1", "a", "alpha", "2025-03-01"), "Alice trained for 3 hours on Saturday. Alice trained for 1.5 hrs on Tuesday.");
    let (pid, text) = passage(store, "r1");
    upsert_fact(store, &training_spec("ep1", "3 hours", "2025-03-01", vec![support(&pid, &text, "3 hours")])).unwrap();
    upsert_fact(store, &training_spec("ep2", "1.5 hrs", "2025-04-15", vec![support(&pid, &text, "1.5 hrs")])).unwrap();
}

fn group_of<'a>(report: &'a crate::facts::aggregate::AdvisoryAggregationReport, predicate: &str) -> Option<&'a crate::facts::aggregate::AdvisoryAggregationGroup> {
    report.groups.iter().find(|g| g.predicate == predicate)
}

#[test]
fn end_to_end_episode_aggregation_with_numeric_summary() {
    let (_d, mut store) = test_store();
    seed_two_episodes(&mut store);
    let report = query_aggregations(&store, "2026-01-15");
    assert!(report.advisory);
    assert_eq!(report.resolution_completeness, "complete");
    let g = group_of(&report, "trained_for").expect("training group");
    assert_eq!(g.operand_count, 2, "distinct dated episodes stay distinct");
    assert_eq!(g.operands[0].valid_from, "2025-03-01", "chronological order");
    assert_eq!(g.operands[1].valid_from, "2025-04-15");
    assert!(g.operands.iter().all(|o| !o.citations.is_empty()), "every operand grounded");
    let summary = g.numeric_summary.clone().expect("same normalized unit summarizes");
    assert_eq!(summary.unit, "hour");
    assert!((summary.sum - 4.5).abs() < 1e-9, "{summary:?}");
    assert_eq!(g.completeness, "complete_within_known_memory");
    assert!(g.advisory);
}

#[test]
fn fact_with_three_supports_is_one_operand_carrying_all_citations() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2025-03-01"), "Alice trained for 3 hours on Saturday. Alice trained for 1.5 hrs on Tuesday. She logged 3 hours again in the evening.");
    let (pid, text) = passage(&store, "r1");
    let three = vec![
        support(&pid, &text, "3 hours"),
        support(&pid, &text, "She logged 3 hours again in the evening"),
    ];
    upsert_fact(&mut store, &training_spec("ep1", "3 hours", "2025-03-01", three)).unwrap();
    upsert_fact(&mut store, &training_spec("ep2", "1.5 hrs", "2025-04-15", vec![support(&pid, &text, "1.5 hrs")])).unwrap();
    // Add a second backing passage in another revision for the same fact.
    imp(&mut store, entry("r2", "a", "alpha", "2025-03-02"), "Confirmed: Alice trained for 3 hours on Saturday.");
    let (pid2, text2) = passage(&store, "r2");
    let reinforce = training_spec("ep1-reinforce", "3 hours", "2025-03-01", vec![support(&pid2, &text2, "3 hours")]);
    let receipt = upsert_fact(&mut store, &reinforce).unwrap();
    assert_eq!(receipt.status, "merged", "same object/date folds into the one episode fact");

    let report = query_aggregations(&store, "2026-01-15");
    let g = group_of(&report, "trained_for").expect("group");
    let ep1 = g.operands.iter().find(|o| o.object_text == "3 hours").expect("episode operand");
    assert_eq!(g.operand_count, 2, "the backed-by-many-supports fact is ONE operand");
    assert!(ep1.citations.len() >= 2, "all surviving eligible citations ride the one operand: {:?}", ep1.citations);
}

fn power_spec(key: &str, object: &str, valid_from: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "drew_power".into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "multi".into(),
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "test".into(), tags: Vec::new(),
        fact_semantics: "episode".into(), supports, support_groups: vec![],
    }
}

fn seed_power_p2_p3(store: &mut Store) {
    imp(store, entry("r2", "a", "alpha", "2025-01-01"), "The device drew 1 MW during the morning test.");
    let (pid2, text2) = passage(store, "r2");
    upsert_fact(store, &power_spec("p2", "1 MW", "2025-01-01", vec![support(&pid2, &text2, "1 MW")])).unwrap();
    imp(store, entry("r3", "a", "alpha", "2025-01-02"), "The device drew 2 mW during the overnight test.");
    let (pid3, text3) = passage(store, "r3");
    upsert_fact(store, &power_spec("p3", "2 mW", "2025-01-02", vec![support(&pid3, &text3, "2 mW")])).unwrap();
}

fn query_power_aggregations(store: &Store, as_of: &str) -> crate::facts::aggregate::AdvisoryAggregationReport {
    fact_search_snapshot(store, &projects(), "Alice drew_power", as_of, "", false)
        .unwrap()
        .rank_with_options(10, true)
        .unwrap()
        .aggregations
        .expect("opt-in aggregations present")
}

#[test]
fn measurement_sensitive_folding_and_surviving_projection_parity() {
    // S1 exact reproduction, oracle-free: the poisoned store (P1 written
    // then revoked) must produce the byte-identical report of the baseline
    // where P1 was never written — "1 MW" + "2 mW", mixed_units, never a
    // phantom milliwatt sum.
    let (_d1, mut base) = test_store();
    seed_power_p2_p3(&mut base);
    let baseline = query_power_aggregations(&base, "2026-01-15");

    let (_d2, mut poisoned) = test_store();
    imp(&mut poisoned, entry("r1", "a", "alpha", "2025-01-01"), "The device drew 1 mW during the morning test.");
    let (pid1, text1) = passage(&poisoned, "r1");
    let r1_receipt = upsert_fact(&mut poisoned, &power_spec("p1", "1 mW", "2025-01-01", vec![support(&pid1, &text1, "1 mW")])).unwrap();
    imp(&mut poisoned, entry("r2", "a", "alpha", "2025-01-01"), "The device drew 1 MW during the morning test.");
    let (pid2, text2) = passage(&poisoned, "r2");
    let r2_receipt = upsert_fact(&mut poisoned, &power_spec("p2", "1 MW", "2025-01-01", vec![support(&pid2, &text2, "1 MW")])).unwrap();
    // Write-time measurement sensitivity: milliwatts and megawatts never
    // fold into one memory even though case-insensitive normalization makes
    // their object texts identical.
    assert_ne!(r1_receipt.fact_id, r2_receipt.fact_id, "mW and MW are distinct memories: {r1_receipt:?} {r2_receipt:?}");
    assert_eq!(r2_receipt.status, "inserted", "no fold across measurement identity: {r2_receipt:?}");
    imp(&mut poisoned, entry("r3", "a", "alpha", "2025-01-02"), "The device drew 2 mW during the overnight test.");
    let (pid3, text3) = passage(&poisoned, "r3");
    upsert_fact(&mut poisoned, &power_spec("p3", "2 mW", "2025-01-02", vec![support(&pid3, &text3, "2 mW")])).unwrap();
    revoke(&poisoned, "r1", "alpha").unwrap();

    let report = query_power_aggregations(&poisoned, "2026-01-15");
    assert_eq!(
        serde_json::to_string(&report).unwrap(),
        serde_json::to_string(&baseline).unwrap(),
        "revoked-P1 store is byte-identical to never-written-P1: {report:?}"
    );
    let g = group_of(&report, "drew_power").expect("power group");
    let objects: Vec<&str> = g.operands.iter().map(|o| o.object_text.as_str()).collect();
    assert!(objects.contains(&"1 MW") && objects.contains(&"2 mW"), "exactly the surviving measurements: {objects:?}");
    assert!(!objects.iter().any(|o| o.contains("3 mW") || *o == "1 mW"), "phantom milliwatt never appears: {objects:?}");
    assert!(g.numeric_summary.is_none(), "mixed units never sum: {g:?}");
    assert!(g.caveats.iter().any(|c| c == "mixed_units"), "{:?}", g.caveats);
}

#[test]
fn legacy_merged_row_ambiguity_and_projection() {
    // Pre-fix legacy shape, constructed by pointer surgery: one facts row
    // (write-time object "1 mW") backed by TWO assertions whose measurement
    // identities disagree.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2025-01-01"), "The device drew 1 mW during the morning test.");
    let (pid1, text1) = passage(&store, "r1");
    let r1_receipt = upsert_fact(&mut store, &power_spec("p1", "1 mW", "2025-01-01", vec![support(&pid1, &text1, "1 mW")])).unwrap();
    imp(&mut store, entry("r2", "a", "alpha", "2025-01-01"), "The device drew 1 MW during the morning test.");
    let (pid2, text2) = passage(&store, "r2");
    let r2_receipt = upsert_fact(&mut store, &power_spec("p2", "1 MW", "2025-01-01", vec![support(&pid2, &text2, "1 MW")])).unwrap();
    imp(&mut store, entry("r3", "a", "alpha", "2025-01-02"), "The device drew 2 mW during the overnight test.");
    let (pid3, text3) = passage(&store, "r3");
    upsert_fact(&mut store, &power_spec("p3", "2 mW", "2025-01-02", vec![support(&pid3, &text3, "2 mW")])).unwrap();

    // Surgery: point the megawatt assertion at the milliwatt fact row and
    // drop the megawatt row — exactly the pre-fix merged shape.
    let a2 = crate::facts::write::assertion_id_for("alpha", "p2");
    store.conn.execute(
        "UPDATE fact_assertions SET fact_id = ?1 WHERE assertion_id = ?2",
        rusqlite::params![r1_receipt.fact_id, a2],
    ).unwrap();
    // Every FK-dependent row of the folded-away megawatt fact moves onto the
    // surviving milliwatt row — exactly what the pre-fix merge left behind.
    for table in ["fact_supports", "fact_idempotency_keys"] {
        store.conn.execute(
            &format!("UPDATE {table} SET fact_id = ?1 WHERE fact_id = ?2"),
            rusqlite::params![r1_receipt.fact_id, r2_receipt.fact_id],
        ).unwrap();
    }
    store.conn.execute("DELETE FROM facts_fts WHERE fact_id = ?1", rusqlite::params![r2_receipt.fact_id]).unwrap();
    store.conn.execute("DELETE FROM facts WHERE fact_id = ?1", rusqlite::params![r2_receipt.fact_id]).unwrap();

    // (a) Both assertions active: the merged row is ambiguous evidence and
    // fails the group closed — never a confident mixed-quantity answer.
    let report = query_power_aggregations(&store, "2026-01-15");
    let g = group_of(&report, "drew_power").expect("power group");
    assert_eq!(g.completeness, "partial", "ambiguous row fails closed: {g:?}");
    assert!(g.numeric_summary.is_none(), "{g:?}");
    assert!(g.caveats.iter().any(|c| c == "ambiguous_measurement"), "{:?}", g.caveats);

    // (b) Revoke the milliwatt assertion's revision: the row projects
    // exactly what the surviving evidence grounds — "1 MW", matching the
    // cited passage — and the group degrades to honest mixed units.
    revoke(&store, "r1", "alpha").unwrap();
    let report = query_power_aggregations(&store, "2026-01-15");
    let g = group_of(&report, "drew_power").expect("power group");
    let objects: Vec<&str> = g.operands.iter().map(|o| o.object_text.as_str()).collect();
    assert!(objects.contains(&"1 MW"), "surviving assertion projects megawatts: {objects:?}");
    assert!(!objects.contains(&"1 mW"), "revoked milliwatt never projects: {objects:?}");
    assert!(!g.caveats.iter().any(|c| c == "ambiguous_measurement"), "single surviving measurement is unambiguous: {:?}", g.caveats);
    assert!(g.caveats.iter().any(|c| c == "mixed_units"), "mixed units against 2 mW: {:?}", g.caveats);
}

#[test]
fn t3_case_distinct_units_conflict_like_distinct_values() {
    // T3 regression: equal-authority, same-date, single-valued state facts
    // "1 mW" and "1 MW" must conflict EXACTLY like "1 mW" vs "2 mW" — the
    // canonical measurement identity makes milliwatts and megawatts strictly
    // distinct objects competing for the one singleton slot.
    for (left, right) in [("1 mW", "1 MW"), ("1 mW", "2 mW")] {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "The device drew power during the morning test.");
        let (pid, text) = passage(&store, "r1");
        let mut lspec = power_spec("left", left, "2026-01-01", vec![support(&pid, &text, "drew power")]);
        lspec.slot_cardinality = "single".into();
        lspec.fact_semantics = "state".into();
        upsert_fact(&mut store, &lspec).unwrap();
        let mut rspec = power_spec("right", right, "2026-01-01", vec![support(&pid, &text, "drew power")]);
        rspec.slot_cardinality = "single".into();
        rspec.fact_semantics = "state".into();
        upsert_fact(&mut store, &rspec).unwrap();

        let out = fact_search_snapshot(&store, &projects(), "Alice drew_power", "2026-01-15", "", false)
            .unwrap()
            .rank_with_options(10, true)
            .unwrap();
        assert_eq!(out.status, "conflicting_evidence", "{left} vs {right} must conflict: {}", out.status);
        let g = out.aggregations.as_ref().and_then(|a| a.groups.iter().find(|g| g.predicate == "drew_power")).expect("aggregation group");
        assert!(g.conflicts_present, "conflicts_present for {left} vs {right}");
        assert!(g.numeric_summary.is_none(), "conflicted measurements never summarize");
    }
}

#[test]
fn t2_write_heals_legacy_merged_row_onto_surviving_measurement() {
    // T2 exact reproduction: legacy pre-fix merged row (write-time text
    // "1 mW", assertions P1 "1 mW" + P2 "1 MW"), P1 revoked, then P4
    // confirms "1 MW" on the same date — the write must MERGE (never insert
    // a competing row), and every read surface projects exactly "1 MW".
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2025-01-01"), "The device drew 1 mW during the morning test.");
    let (pid1, text1) = passage(&store, "r1");
    let r1_receipt = upsert_fact(&mut store, &power_spec("p1", "1 mW", "2025-01-01", vec![support(&pid1, &text1, "1 mW")])).unwrap();
    imp(&mut store, entry("r2", "a", "alpha", "2025-01-01"), "The device drew 1 MW during the morning test.");
    let (pid2, text2) = passage(&store, "r2");
    let r2_receipt = upsert_fact(&mut store, &power_spec("p2", "1 MW", "2025-01-01", vec![support(&pid2, &text2, "1 MW")])).unwrap();

    // Pre-fix legacy surgery: fold the megawatt assertion onto the
    // milliwatt row and drop the megawatt row.
    let a2 = crate::facts::write::assertion_id_for("alpha", "p2");
    store.conn.execute(
        "UPDATE fact_assertions SET fact_id = ?1 WHERE assertion_id = ?2",
        rusqlite::params![r1_receipt.fact_id, a2],
    ).unwrap();
    for table in ["fact_supports", "fact_idempotency_keys"] {
        store.conn.execute(
            &format!("UPDATE {table} SET fact_id = ?1 WHERE fact_id = ?2"),
            rusqlite::params![r1_receipt.fact_id, r2_receipt.fact_id],
        ).unwrap();
    }
    store.conn.execute("DELETE FROM facts_fts WHERE fact_id = ?1", rusqlite::params![r2_receipt.fact_id]).unwrap();
    store.conn.execute("DELETE FROM facts WHERE fact_id = ?1", rusqlite::params![r2_receipt.fact_id]).unwrap();
    revoke(&store, "r1", "alpha").unwrap();

    // P4 confirms the surviving megawatt measurement on the same date.
    imp(&mut store, entry("r4", "a", "alpha", "2025-01-01"), "Confirmed: the device drew 1 MW during the morning test.");
    let (pid4, text4) = passage(&store, "r4");
    let receipt = upsert_fact(&mut store, &power_spec("p4", "1 MW", "2025-01-01", vec![support(&pid4, &text4, "1 MW")])).unwrap();
    assert_eq!(receipt.status, "merged", "P4 merges into the healed row, never a competing insert: {receipt:?}");
    assert_eq!(receipt.fact_id, r1_receipt.fact_id, "the merge target is the legacy row itself");

    // Control: never-written-P1 baseline — P2 then P4 — merges identically.
    let (_d2, mut control) = test_store();
    imp(&mut control, entry("r2", "a", "alpha", "2025-01-01"), "The device drew 1 MW during the morning test.");
    let (cpid2, ctext2) = passage(&control, "r2");
    upsert_fact(&mut control, &power_spec("p2", "1 MW", "2025-01-01", vec![support(&cpid2, &ctext2, "1 MW")])).unwrap();
    imp(&mut control, entry("r4", "a", "alpha", "2025-01-01"), "Confirmed: the device drew 1 MW during the morning test.");
    let (cpid4, ctext4) = passage(&control, "r4");
    let control_receipt = upsert_fact(&mut control, &power_spec("p4", "1 MW", "2025-01-01", vec![support(&cpid4, &ctext4, "1 MW")])).unwrap();
    assert_eq!(control_receipt.status, "merged", "control merge parity");

    // Read surfaces: exactly ONE hit, object exactly "1 MW" — never "1 mW".
    let out = fact_search_snapshot(&store, &projects(), "Alice drew_power", "2026-01-15", "", false)
        .unwrap()
        .rank_with_options(10, true)
        .unwrap();
    assert_eq!(out.facts.len(), 1, "one consolidated hit: {:?}", out.facts.iter().map(|f| &f.object).collect::<Vec<_>>());
    assert_eq!(out.facts[0].object, "1 MW", "surviving measurement projects everywhere: {:?}", out.facts[0].object);

    let report = query_power_aggregations(&store, "2026-01-15");
    let g = group_of(&report, "drew_power").expect("power group");
    assert_eq!(g.operand_count, 1, "one operand: {g:?}");
    let operand = &g.operands[0];
    assert_eq!(operand.object_text, "1 MW", "the one operand is the surviving measurement");
    assert!(operand.citations.len() >= 2, "P2 AND P4 citations ride the operand: {:?}", operand.citations);
    assert!(g.numeric_summary.is_none(), "never a phantom 2 MW sum: {:?}", g.numeric_summary);

    // Durable healing: the facts row itself now carries the surviving text.
    let durable: String = store.conn.query_row(
        "SELECT object_text FROM facts WHERE fact_id = ?1",
        rusqlite::params![r1_receipt.fact_id],
        |r| r.get(0),
    ).unwrap();
    assert_eq!(durable, "1 MW", "durable row healed inside the write transaction");
}

fn power_spec_single(key: &str, object: &str, valid_from: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    let mut spec = power_spec(key, object, valid_from, supports);
    spec.slot_cardinality = "single".into();
    spec.fact_semantics = "state".into();
    spec
}

#[test]
fn t2_legacy_singleton_healing_conflicts_with_live_milliwatt_row() {
    // Legacy merged singleton (write-time text "1 mW", assertions P1
    // "1 mW" + P2 "1 MW"), P1 revoked AFTER a separate live "1 mW" row was
    // inserted. The surviving evidence projects "1 MW" unambiguously — so
    // at read time the legacy row must conflict with the same-date live
    // "1 mW" row, never falsely agree with it through its stale write-time
    // text. The write-time merge shield (open conflict never mergeable) is
    // what makes the two-row construction possible at all.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2025-01-01"), "The device drew 1 mW during the morning test.");
    let (pid1, text1) = passage(&store, "r1");
    let r1_receipt = upsert_fact(&mut store, &power_spec_single("p1", "1 mW", "2025-01-01", vec![support(&pid1, &text1, "1 mW")])).unwrap();
    imp(&mut store, entry("r2", "a", "alpha", "2025-01-01"), "The device drew 1 MW during the morning test.");
    let (pid2, text2) = passage(&store, "r2");
    let r2_receipt = upsert_fact(&mut store, &power_spec_single("p2", "1 MW", "2025-01-01", vec![support(&pid2, &text2, "1 MW")])).unwrap();

    // Legacy surgery: fold the megawatt assertion onto the milliwatt row.
    let a2 = crate::facts::write::assertion_id_for("alpha", "p2");
    store.conn.execute(
        "UPDATE fact_assertions SET fact_id = ?1 WHERE assertion_id = ?2",
        rusqlite::params![r1_receipt.fact_id, a2],
    ).unwrap();
    for table in ["fact_supports", "fact_idempotency_keys"] {
        store.conn.execute(
            &format!("UPDATE {table} SET fact_id = ?1 WHERE fact_id = ?2"),
            rusqlite::params![r1_receipt.fact_id, r2_receipt.fact_id],
        ).unwrap();
    }
    store.conn.execute("DELETE FROM facts_fts WHERE fact_id = ?1", rusqlite::params![r2_receipt.fact_id]).unwrap();
    store.conn.execute("DELETE FROM facts WHERE fact_id = ?1", rusqlite::params![r2_receipt.fact_id]).unwrap();

    // While BOTH assertions live, the row is an open measurement conflict —
    // a fresh "1 mW" write can never merge into it and inserts row M.
    imp(&mut store, entry("r3", "a", "alpha", "2025-01-01"), "Independent probe: the device drew 1 mW.");
    let (pid3, text3) = passage(&store, "r3");
    let m_receipt = upsert_fact(&mut store, &power_spec_single("p3", "1 mW", "2025-01-01", vec![support(&pid3, &text3, "1 mW")])).unwrap();
    assert_eq!(m_receipt.status, "inserted", "open-conflict row is never a merge target: {m_receipt:?}");
    assert_ne!(m_receipt.fact_id, r1_receipt.fact_id);

    // Revoke P1: the legacy row's surviving evidence is unambiguously "1 MW".
    revoke(&store, "r1", "alpha").unwrap();

    let out = fact_search_snapshot(&store, &projects(), "Alice drew_power", "2026-01-15", "", false)
        .unwrap()
        .rank_with_options(10, true)
        .unwrap();
    assert_eq!(out.status, "conflicting_evidence", "surviving 1 MW vs live 1 mW must conflict: {}", out.status);
    let legacy = out.facts.iter().find(|f| f.object == "1 MW").unwrap_or_else(|| panic!("legacy row projects 1 MW: {:?}", out.facts.iter().map(|f| &f.object).collect::<Vec<_>>()));
    assert_eq!(legacy.status, "conflicted", "legacy singleton row is conflicted, never silently agreeing: {legacy:?}");
    let live = out.facts.iter().find(|f| f.object == "1 mW").expect("live milliwatt row present");
    assert_eq!(live.status, "conflicted", "live milliwatt row is conflicted: {live:?}");
}

#[test]
fn t2_open_measurement_conflict_blocks_merging() {
    // T2 negative control: a legacy row whose surviving assertions STILL
    // disagree on measurements ("1 mW" + "1 MW" both live) must never absorb
    // a new write — agreeing with one side of an open conflict inserts a new
    // row instead of reinforcing the conflict forever.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2025-01-01"), "The device drew 1 mW during the morning test.");
    let (pid1, text1) = passage(&store, "r1");
    let r1_receipt = upsert_fact(&mut store, &power_spec("p1", "1 mW", "2025-01-01", vec![support(&pid1, &text1, "1 mW")])).unwrap();
    imp(&mut store, entry("r2", "a", "alpha", "2025-01-01"), "The device drew 1 MW during the morning test.");
    let (pid2, text2) = passage(&store, "r2");
    let r2_receipt = upsert_fact(&mut store, &power_spec("p2", "1 MW", "2025-01-01", vec![support(&pid2, &text2, "1 MW")])).unwrap();
    let a2 = crate::facts::write::assertion_id_for("alpha", "p2");
    store.conn.execute(
        "UPDATE fact_assertions SET fact_id = ?1 WHERE assertion_id = ?2",
        rusqlite::params![r1_receipt.fact_id, a2],
    ).unwrap();
    for table in ["fact_supports", "fact_idempotency_keys"] {
        store.conn.execute(
            &format!("UPDATE {table} SET fact_id = ?1 WHERE fact_id = ?2"),
            rusqlite::params![r1_receipt.fact_id, r2_receipt.fact_id],
        ).unwrap();
    }
    store.conn.execute("DELETE FROM facts_fts WHERE fact_id = ?1", rusqlite::params![r2_receipt.fact_id]).unwrap();
    store.conn.execute("DELETE FROM facts WHERE fact_id = ?1", rusqlite::params![r2_receipt.fact_id]).unwrap();
    // NO revocation — both assertions survive with disagreeing measurements.

    imp(&mut store, entry("r4", "a", "alpha", "2025-01-01"), "Confirmed: the device drew 1 MW during the morning test.");
    let (pid4, text4) = passage(&store, "r4");
    let receipt = upsert_fact(&mut store, &power_spec("p4", "1 MW", "2025-01-01", vec![support(&pid4, &text4, "1 MW")])).unwrap();
    assert_eq!(receipt.status, "inserted", "open measurement conflict is never mergeable: {receipt:?}");
    assert_ne!(receipt.fact_id, r1_receipt.fact_id);
}

#[test]
fn foreign_project_fact_is_invisible_with_oracle_free_parity() {
    // Baseline: clean store, alpha facts only.
    let (_d1, mut base) = test_store();
    seed_two_episodes(&mut base);
    let baseline = query_aggregations(&base, "2026-01-15");

    // Poisoned: identical PLUS a foreign-project measurement fact.
    let (_d2, mut poisoned) = test_store();
    seed_two_episodes(&mut poisoned);
    imp(&mut poisoned, entry("rb", "b", "beta", "2025-03-01"), "Alice trained for 99 hours in the foreign project.");
    let (pidb, textb) = passage(&poisoned, "rb");
    let mut foreign = training_spec("foreign-ep", "99 hours", "2025-03-05", vec![support(&pidb, &textb, "99 hours")]);
    foreign.project = "beta".into();
    upsert_fact(&mut poisoned, &foreign).unwrap();

    let poisoned_report = query_aggregations(&poisoned, "2026-01-15");
    assert_eq!(
        serde_json::to_string(&poisoned_report).unwrap(),
        serde_json::to_string(&baseline).unwrap(),
        "foreign-project fact changes NOTHING — oracle-free parity with the never-written baseline"
    );
}

#[test]
fn retracted_future_and_wrong_scope_facts_never_enter() {
    // Spec scenario: a PROD-scoped read. Unscoped base facts are the base
    // belief in every scope, so the prod baseline carries the two episodes;
    // the staging-scoped fact must be invisible in exactly the way the fact
    // search response itself already enforces.
    let (_d1, mut base) = test_store();
    seed_two_episodes(&mut base);
    let baseline = query_aggregations_scoped(&base, "2026-01-15", "prod");

    let (_d2, mut poisoned) = test_store();
    seed_two_episodes(&mut poisoned);
    imp(&mut poisoned, entry("rp", "a", "alpha", "2025-05-01"), "Alice trained for 7 hours extra.");
    let (pidp, textp) = passage(&poisoned, "rp");

    // (a) A fact whose only support is then revoked.
    upsert_fact(&mut poisoned, &training_spec("revoked-ep", "7 hours", "2025-05-01", vec![support(&pidp, &textp, "7 hours")])).unwrap();
    revoke(&poisoned, "rp", "alpha").unwrap();

    // (b) A fact grounded in LIVE evidence but valid only in the future.
    imp(&mut poisoned, entry("rf", "a", "alpha", "2025-05-02"), "Alice trained for 8 hours upcoming.");
    let (pidf, textf) = passage(&poisoned, "rf");
    upsert_fact(&mut poisoned, &training_spec("future-ep", "8 hours", "2027-01-01", vec![support(&pidf, &textf, "8 hours")])).unwrap();

    // (c) A staging-scoped fact read during a prod read.
    imp(&mut poisoned, entry("rs", "a", "alpha", "2025-05-03"), "Alice trained for 9 hours in staging.");
    let (pids, texts) = passage(&poisoned, "rs");
    let mut scoped = training_spec("staging-ep", "9 hours", "2025-05-03", vec![support(&pids, &texts, "9 hours")]);
    scoped.scope = "staging".into();
    upsert_fact(&mut poisoned, &scoped).unwrap();

    let report = query_aggregations_scoped(&poisoned, "2026-01-15", "prod");
    assert_eq!(
        serde_json::to_string(&report).unwrap(),
        serde_json::to_string(&baseline).unwrap(),
        "retracted + future + wrong-scope facts change NOTHING: {report:?}"
    );
    let g = group_of(&report, "trained_for").expect("group");
    assert_eq!(g.operand_count, 2);
    assert!(g.numeric_summary.is_some(), "no poisoned operand suppresses the honest summary");
}

#[test]
fn corrected_fact_never_double_counts_the_superseded_value() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2025-03-01"), "Alice trained for 3 hours on Saturday. Correction: Alice trained for 4 hours on Saturday.");
    let (pid, text) = passage(&store, "r1");
    // Single-cardinality slot: the 4-hour correction supersedes the 3-hour base.
    let mut base_spec = training_spec("ep-base", "3 hours", "2025-03-01", vec![support(&pid, &text, "Alice trained for 3 hours on Saturday")]);
    base_spec.slot_cardinality = "single".into();
    base_spec.fact_semantics = "state".into();
    base_spec.predicate = "training_duration".into();
    upsert_fact(&mut store, &base_spec).unwrap();
    let mut correction = training_spec("ep-correction", "4 hours", "2025-03-02", vec![support(&pid, &text, "Alice trained for 4 hours on Saturday")]);
    correction.slot_cardinality = "single".into();
    correction.fact_semantics = "state".into();
    correction.predicate = "training_duration".into();
    upsert_fact(&mut store, &correction).unwrap();

    let report = fact_search_snapshot(&store, &projects(), "Alice training_duration", "2026-01-15", "", false)
        .unwrap()
        .rank_with_options(10, true)
        .unwrap()
        .aggregations
        .expect("aggregations");
    let g = group_of(&report, "training_duration").expect("group");
    assert_eq!(g.operand_count, 1, "the superseded value never double-counts: {g:?}");
    assert_eq!(g.operands[0].object_text, "4 hours");
}

#[test]
fn conflicted_group_is_fail_closed_end_to_end() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2025-03-01"), "Alice trained for 3 hours. Alice trained for 5 hours.");
    let (pid, text) = passage(&store, "r1");
    let mut left = training_spec("ep-left", "3 hours", "2025-03-01", vec![support(&pid, &text, "3 hours")]);
    left.slot_cardinality = "single".into();
    left.fact_semantics = "state".into();
    left.predicate = "training_duration".into();
    upsert_fact(&mut store, &left).unwrap();
    let mut right = training_spec("ep-right", "5 hours", "2025-03-01", vec![support(&pid, &text, "5 hours")]);
    right.slot_cardinality = "single".into();
    right.fact_semantics = "state".into();
    right.predicate = "training_duration".into();
    upsert_fact(&mut store, &right).unwrap();

    let report = fact_search_snapshot(&store, &projects(), "Alice training_duration", "2026-01-15", "", false)
        .unwrap()
        .rank_with_options(10, true)
        .unwrap()
        .aggregations
        .expect("aggregations");
    let g = group_of(&report, "training_duration").expect("conflicted group still surfaces");
    assert!(g.conflicts_present, "{g:?}");
    assert!(g.numeric_summary.is_none(), "conflict suppresses numeric summary");
    assert_eq!(g.completeness, "partial");
    assert_eq!(g.operand_count, 2, "both citation-linked operands returned honestly");
    assert!(g.operands.iter().all(|o| !o.citations.is_empty()));
}

#[test]
fn default_rank_carries_no_aggregations() {
    let (_d, mut store) = test_store();
    seed_two_episodes(&mut store);
    let out = search_facts(&store, &projects(), "Alice trained_for", "2026-01-15", "", false, 10).unwrap();
    assert!(out.aggregations.is_none(), "default responses are byte-identical: no aggregations field");
    assert!(out.facts.iter().all(|f| !f.citations.is_empty()));
}

// -------------------------------------------------------------------
// V2: cross-project, cross-entity and cross-scope grouping isolation
// -------------------------------------------------------------------

fn training_spec_in(project: &str, key: &str, object: &str, valid_from: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    let mut s = training_spec(key, object, valid_from, supports);
    s.project = project.into();
    s
}

fn state_spec_scoped(key: &str, object: &str, valid_from: &str, scope: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: scope.into(),
        subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "training_duration".into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "single".into(),
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "test".into(), tags: Vec::new(),
        fact_semantics: "state".into(), supports, support_groups: vec![],
    }
}

#[test]
fn multi_project_alices_never_merge_into_one_group() {
    let (_d, mut store) = test_store();
    // alpha Alice trained 3 hours; a DISTINCT public-project Alice trained
    // 5 hours. Entity identities are project-local, so these are two
    // different people who happen to share a display name.
    imp(&mut store, entry("ra", "a", "alpha", "2025-03-01"), "Alice trained for 3 hours on Saturday.");
    let (pa, ta) = passage(&store, "ra");
    upsert_fact(&mut store, &training_spec_in("alpha", "ep-alpha", "3 hours", "2025-03-01", vec![support(&pa, &ta, "3 hours")])).unwrap();
    imp(&mut store, entry("rp", "a", "public", "2025-03-01"), "Alice trained for 5 hours on Sunday.");
    let (pp, tp) = passage(&store, "rp");
    upsert_fact(&mut store, &training_spec_in("public", "ep-public", "5 hours", "2025-03-02", vec![support(&pp, &tp, "5 hours")])).unwrap();

    // Multi-project caller sees both — as TWO groups, never summed.
    let projects = vec!["alpha".to_string(), "public".to_string()];
    let report = fact_search_snapshot(&store, &projects, "Alice trained_for", "2026-01-15", "", false)
        .unwrap()
        .rank_with_options(10, true)
        .unwrap()
        .aggregations
        .expect("aggregations present");
    let groups: Vec<_> = report.groups.iter().filter(|g| g.predicate == "trained_for").collect();
    assert_eq!(groups.len(), 2, "two project-local Alices stay two groups: {report:?}");
    assert_ne!(groups[0].group_key, groups[1].group_key, "collision-free keys");
    assert!(groups.iter().all(|g| g.operand_count == 1), "never merged nor summed: {groups:?}");
    let sums: Vec<f64> = groups.iter().map(|g| g.numeric_summary.as_ref().map(|s| s.sum).unwrap_or(0.0)).collect();
    assert!(!sums.iter().any(|s| (s - 8.0).abs() < 1e-9), "3 + 5 never sums across projects: {sums:?}");
    let objects: Vec<&str> = groups.iter().map(|g| g.operands[0].object_text.as_str()).collect();
    assert!(objects.contains(&"3 hours") && objects.contains(&"5 hours"), "{objects:?}");
}

#[test]
fn unscoped_read_never_sums_across_environments() {
    let (_d, mut store) = test_store();
    // Alice's training_duration is 3 hours in prod and 5 hours in staging —
    // single-cardinality state in two separate environments. An unscoped
    // read keeps them in separate scope lanes exactly like slot identity.
    imp(&mut store, entry("rprod", "a", "alpha", "2025-03-01"), "Alice trains 3 hours in prod.");
    let (pp1, tp1) = passage(&store, "rprod");
    upsert_fact(&mut store, &state_spec_scoped("st-prod", "3 hours", "2025-03-01", "prod", vec![support(&pp1, &tp1, "3 hours")])).unwrap();
    imp(&mut store, entry("rstag", "a", "alpha", "2025-03-01"), "Alice trains 5 hours in staging.");
    let (pp2, tp2) = passage(&store, "rstag");
    upsert_fact(&mut store, &state_spec_scoped("st-staging", "5 hours", "2025-03-01", "staging", vec![support(&pp2, &tp2, "5 hours")])).unwrap();

    let report = fact_search_snapshot(&store, &projects(), "Alice training_duration", "2026-01-15", "", false)
        .unwrap()
        .rank_with_options(10, true)
        .unwrap()
        .aggregations
        .expect("aggregations present");
    let groups: Vec<_> = report.groups.iter().filter(|g| g.predicate == "training_duration").collect();
    assert_eq!(groups.len(), 2, "prod and staging stay separate groups on unscoped reads: {report:?}");
    assert_ne!(groups[0].group_key, groups[1].group_key);
    assert!(groups.iter().all(|g| g.operand_count == 1), "never summed 3 + 5 across environments");
    assert!(groups.iter().all(|g| g.numeric_summary.is_none()), "single operands never summarize");
    let lanes: Vec<&str> = groups.iter().map(|g| g.operands[0].scope.as_str()).collect();
    assert!(lanes.contains(&"prod") && lanes.contains(&"staging"), "{lanes:?}");
}

// ---------------------------------------------------------------------------
// F1 — exact aggregation membership independent of the BM25(64)/dense(24)
// ranking caps. Lexical completeness is proven at 63/64/65/128 matching
// episodes and across interleaved multi-group workloads exceeding 64 total.
// ---------------------------------------------------------------------------

fn episode_spec(key: &str, subject: &str, hours: u32, valid_from: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: subject.into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: "trained_for".into(), object_text: format!("{hours} hours"), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: "multi".into(),
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "test".into(),
        tags: vec!["logged".into()],
        fact_semantics: "episode".into(), supports, support_groups: vec![],
    }
}

/// Write `count` uniform training episodes for one subject, all sharing one
/// backing passage (scale fixtures cannot afford one revision per fact).
/// Distinct valid_from dates keep every episode a distinct fact.
fn seed_episode_batch(store: &mut Store, rev: &str, key_prefix: &str, subject: &str, count: usize, hours: u32) {
    imp(store, entry(rev, "a", "alpha", "2025-01-01"), "Training episodes logged in the batch evidence record.");
    let (pid, text) = passage(store, rev);
    for i in 0..count {
        let valid_from = format!("2025-{:02}-{:02}", 1 + i / 28, 1 + i % 28);
        let sp = support(&pid, &text, "episodes logged");
        upsert_fact(store, &episode_spec(&format!("{key_prefix}-{i}"), subject, hours, &valid_from, vec![sp])).unwrap();
    }
}

fn query_logged_aggregations(store: &Store, query: &str, as_of: &str) -> crate::facts::aggregate::AdvisoryAggregationReport {
    fact_search_snapshot(store, &projects(), query, as_of, "", false)
        .unwrap()
        .rank_with_options(10, true)
        .unwrap()
        .aggregations
        .expect("opt-in aggregations present")
}

fn trained_group<'a>(report: &'a crate::facts::aggregate::AdvisoryAggregationReport, subject: &str) -> &'a crate::facts::aggregate::AdvisoryAggregationGroup {
    report.groups.iter().find(|g| g.subject == subject && g.predicate == "trained_for")
        .unwrap_or_else(|| panic!("{subject} trained_for group missing: {:?}", report.groups.iter().map(|g| (g.subject.clone(), g.predicate.clone())).collect::<Vec<_>>()))
}

#[test]
fn f1_lexical_membership_exact_at_63_and_64_episodes() {
    for (count, expected) in [(63usize, 2016.0f64), (64, 2048.0)] {
        let (_d, mut store) = test_store();
        seed_episode_batch(&mut store, &format!("rb{count}"), "ep", "Eve", count, 32);
        let report = query_logged_aggregations(&store, "logged", "2026-01-15");
        let g = trained_group(&report, "Eve");
        assert_eq!(g.operand_count, count, "exact membership at {count} — the BM25 rank cap never limits aggregation membership");
        assert!(!g.truncated, "{count} <= 64 operands fit the per-group cap: {g:?}");
        assert_eq!(g.completeness, "complete_within_known_memory");
        let summary = g.numeric_summary.clone().expect("exact sum present");
        assert!((summary.sum - expected).abs() < 1e-9, "{count} episodes of 32 hours sum to {expected}: {summary:?}");
    }
}

#[test]
fn f1_beyond_64_episodes_fail_closed_never_silently_sum() {
    for count in [65usize, 128] {
        let (_d, mut store) = test_store();
        seed_episode_batch(&mut store, &format!("rb{count}"), "ep", "Eve", count, 32);
        for query in ["logged", "Eve logged"] {
            let report = query_logged_aggregations(&store, query, "2026-01-15");
            let g = trained_group(&report, "Eve");
            assert_eq!(g.operand_count, 64, "the operand display cap retains exactly 64 of the {count} exact members: query {query}");
            assert!(g.truncated, "{count} > 64 operand cap: query {query}");
            assert_eq!(g.completeness, "partial", "query {query}");
            assert!(g.numeric_summary.is_none(), "never silently emit a truncated sum: query {query}");
            assert!(g.caveats.iter().any(|c| c == "truncated"), "query {query}: {:?}", g.caveats);
        }
    }
}

#[test]
fn f1_interleaved_groups_both_exact_beyond_64_total() {
    // 40 Alice + 40 Bob = 80 lexical matches across two groups: BOTH groups
    // are complete with exact sums — the rank cap never starves either one.
    let (_d, mut store) = test_store();
    seed_episode_batch(&mut store, "rab", "ep-a", "Alice", 40, 20);
    seed_episode_batch(&mut store, "rbb", "ep-b", "Bob", 40, 5);
    let report = query_logged_aggregations(&store, "logged", "2026-01-15");
    let alice = trained_group(&report, "Alice");
    let bob = trained_group(&report, "Bob");
    assert_eq!(alice.operand_count, 40);
    assert_eq!(bob.operand_count, 40);
    assert_eq!(alice.completeness, "complete_within_known_memory");
    assert_eq!(bob.completeness, "complete_within_known_memory");
    assert!((alice.numeric_summary.clone().expect("alice sum").sum - 800.0).abs() < 1e-9);
    assert!((bob.numeric_summary.clone().expect("bob sum").sum - 200.0).abs() < 1e-9);
    assert!(!report.truncated, "no cap bit anywhere: {:?}", report.caveats);

    // 65 Alice + 10 Bob = 75 total: Alice exceeds the per-group operand cap
    // and fails closed; Bob stays complete with his exact sum.
    let (_d2, mut store2) = test_store();
    seed_episode_batch(&mut store2, "rac", "ep-a", "Alice", 65, 20);
    seed_episode_batch(&mut store2, "rbc", "ep-b", "Bob", 10, 5);
    let report2 = query_logged_aggregations(&store2, "logged", "2026-01-15");
    let alice2 = trained_group(&report2, "Alice");
    let bob2 = trained_group(&report2, "Bob");
    assert_eq!(alice2.operand_count, 64, "Alice's display is capped — truncation is the honest signal that membership exceeded it");
    assert!(alice2.truncated);
    assert_eq!(alice2.completeness, "partial");
    assert!(alice2.numeric_summary.is_none());
    assert_eq!(bob2.operand_count, 10);
    assert_eq!(bob2.completeness, "complete_within_known_memory", "Bob's intact group never inherits Alice's truncation");
    assert!((bob2.numeric_summary.clone().expect("bob exact sum").sum - 50.0).abs() < 1e-9);
    assert!(!bob2.truncated);
    assert!(report2.truncated, "report-level rollup reflects Alice's operand truncation");
}

// ---------------------------------------------------------------------------
// F4 — scope-lane identity is case-exact and numeric summaries are restricted
// to additive episode semantics.
// ---------------------------------------------------------------------------

fn quota_spec(key: &str, object: &str, cardinality: &str, scope: &str, semantics: &str, valid_from: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    let mut s = training_spec(key, object, valid_from, supports);
    s.predicate = "quota".into();
    s.slot_cardinality = cardinality.into();
    s.scope = scope.into();
    s.fact_semantics = semantics.into();
    s
}

#[test]
fn f4_unscoped_read_separates_case_exact_scope_lanes() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rq1", "a", "alpha", "2025-01-01"), "Alice quota evidence PROD prod.");
    let (pid, text) = passage(&store, "rq1");
    upsert_fact(&mut store, &quota_spec("q-prod-upper", "3 hours", "single", "PROD", "state", "2025-01-01", vec![support(&pid, &text, "PROD")])).unwrap();
    upsert_fact(&mut store, &quota_spec("q-prod-lower", "7 hours", "single", "prod", "state", "2025-01-02", vec![support(&pid, &text, "prod")])).unwrap();

    // Unscoped read: PROD and prod are exact separate lanes — two groups of
    // one operand each, never merged into 10 hours.
    let report = fact_search_snapshot(&store, &projects(), "Alice quota", "2026-01-15", "", false)
        .unwrap().rank_with_options(10, true).unwrap().aggregations.expect("aggregations");
    let groups: Vec<_> = report.groups.iter().filter(|g| g.predicate == "quota").collect();
    assert_eq!(groups.len(), 2, "case-distinct scope lanes never merge: {:?}", groups.iter().map(|g| g.operands[0].scope.clone()).collect::<Vec<_>>());
    for g in &groups {
        assert_eq!(g.operand_count, 1, "{g:?}");
    }
    let lanes: Vec<&str> = groups.iter().map(|g| g.operands[0].scope.as_str()).collect();
    assert!(lanes.contains(&"PROD") && lanes.contains(&"prod"), "{lanes:?}");

    // Scoped read "prod": only the prod-scoped 7-hour fact is visible.
    let scoped = fact_search_snapshot(&store, &projects(), "Alice quota", "2026-01-15", "prod", false)
        .unwrap().rank_with_options(10, true).unwrap().aggregations.expect("aggregations");
    let sgroups: Vec<_> = scoped.groups.iter().filter(|g| g.predicate == "quota").collect();
    assert_eq!(sgroups.len(), 1, "scoped read resolves one winner: {:?}", sgroups.len());
    assert_eq!(sgroups[0].operand_count, 1);
    assert_eq!(sgroups[0].operands[0].object_text, "7 hours");
}

#[test]
fn f4_state_semantics_never_blindly_sum() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rq2", "a", "alpha", "2025-01-01"), "Alice quota measurements recorded.");
    let (pid, text) = passage(&store, "rq2");
    upsert_fact(&mut store, &quota_spec("q-m1", "3 hours", "multi", "", "membership", "2025-01-01", vec![support(&pid, &text, "quota")])).unwrap();
    upsert_fact(&mut store, &quota_spec("q-m2", "7 hours", "multi", "", "membership", "2025-01-02", vec![support(&pid, &text, "quota")])).unwrap();
    let report = fact_search_snapshot(&store, &projects(), "Alice quota", "2026-01-15", "", false)
        .unwrap().rank_with_options(10, true).unwrap().aggregations.expect("aggregations");
    let g = report.groups.iter().find(|g| g.predicate == "quota").expect("quota group");
    assert_eq!(g.operand_count, 2);
    assert!(g.numeric_summary.is_none(), "state measurements are never blindly summed: {g:?}");
    assert!(g.caveats.iter().any(|c| c == "non_additive_semantics"), "{:?}", g.caveats);

    // Control: identical shape but episode semantics DOES summarize.
    let (_d2, mut store2) = test_store();
    imp(&mut store2, entry("rq3", "a", "alpha", "2025-01-01"), "Alice quota measurements recorded.");
    let (pid2, text2) = passage(&store2, "rq3");
    upsert_fact(&mut store2, &quota_spec("q-e1", "3 hours", "multi", "", "episode", "2025-01-01", vec![support(&pid2, &text2, "quota")])).unwrap();
    upsert_fact(&mut store2, &quota_spec("q-e2", "7 hours", "multi", "", "episode", "2025-01-02", vec![support(&pid2, &text2, "quota")])).unwrap();
    let report2 = fact_search_snapshot(&store2, &projects(), "Alice quota", "2026-01-15", "", false)
        .unwrap().rank_with_options(10, true).unwrap().aggregations.expect("aggregations");
    let g2 = report2.groups.iter().find(|g| g.predicate == "quota").expect("episode quota group");
    assert!((g2.numeric_summary.clone().expect("episode sum").sum - 10.0).abs() < 1e-9);
    assert!(!g2.caveats.iter().any(|c| c == "non_additive_semantics"));
}

// ---------------------------------------------------------------------------
// F8 — component-local degradation: a disconnected over-depth chain degrades
// report-level resolution honesty but never touches healthy groups, while a
// connected chain degrades exactly the group it touches.
// ---------------------------------------------------------------------------

fn seed_depth_chain(store: &mut Store, pid: &str, text: &str, prefix: &str, subject_prefix: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for i in 0..12 {
        let sp = support(pid, text, "evidence");
        let f = spec_full(&format!("{prefix}-{i}"), &format!("{subject_prefix}{i}"), "needs", &format!("stage{i}"), "multi", "2025-01-01", vec![sp]);
        ids.push(upsert_fact(store, &f).unwrap().fact_id);
    }
    for w in ids.windows(2) {
        edge(store, &w[0], &w[1], "depends_on");
    }
    ids
}

#[test]
fn f8_disconnected_chain_leaves_healthy_group_exact() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rd1", "a", "alpha", "2025-01-01"), "Chain evidence and training evidence.");
    let (pid, text) = passage(&store, "rd1");
    // Alice's two healthy training episodes.
    upsert_fact(&mut store, &training_spec("ep1", "1 hours", "2025-03-01", vec![support(&pid, &text, "training")])).unwrap();
    upsert_fact(&mut store, &training_spec("ep2", "2 hours", "2025-04-01", vec![support(&pid, &text, "training")])).unwrap();
    // Bob's disconnected 12-node depends_on chain blows the depth budget.
    seed_depth_chain(&mut store, &pid, &text, "dc", "BobChain");

    let report = query_aggregations(&store, "2026-01-15");
    assert_eq!(report.resolution_completeness, "depth_exceeded", "report-level observability stays honest: {:?}", report.resolution_completeness);
    assert!(report.caveats.iter().any(|c| c == "resolution_incomplete"), "{:?}", report.caveats);
    let g = trained_group(&report, "Alice");
    assert!(!g.degraded_present, "Alice's group is disconnected from the chain: {g:?}");
    assert!(!g.truncated, "a healthy disconnected group is never force-truncated: {g:?}");
    assert_eq!(g.completeness, "complete_within_known_memory");
    let summary = g.numeric_summary.clone().expect("exact summary survives unrelated degradation");
    assert!((summary.sum - 3.0).abs() < 1e-9, "{summary:?}");
}

#[test]
fn f8_connected_chain_degrades_exactly_the_touched_group() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rd2", "a", "alpha", "2025-01-01"), "Chain evidence and training evidence.");
    let (pid, text) = passage(&store, "rd2");
    upsert_fact(&mut store, &training_spec("ep1", "1 hours", "2025-03-01", vec![support(&pid, &text, "training")])).unwrap();
    upsert_fact(&mut store, &training_spec("ep2", "2 hours", "2025-04-01", vec![support(&pid, &text, "training")])).unwrap();
    let ep3 = upsert_fact(&mut store, &training_spec("ep3", "4 hours", "2025-05-01", vec![support(&pid, &text, "training")])).unwrap().fact_id;
    // ep3 depends on a 12-node chain — resolution depth budget blows up
    // exactly inside Alice's logical group.
    let chain = seed_depth_chain(&mut store, &pid, &text, "dc", "ChainNode");
    edge(&mut store, &ep3, &chain[0], "depends_on");

    let report = fact_search_snapshot(&store, &projects(), "Alice trained_for", "2026-01-15", "", false)
        .unwrap().rank_with_options(10, true).unwrap().aggregations.expect("aggregations");
    let g = trained_group(&report, "Alice");
    assert!(g.degraded_present, "the connected chain degrades Alice's group: {g:?}");
    assert_eq!(g.completeness, "partial");
    assert!(g.numeric_summary.is_none(), "degraded groups never emit exact-looking sums: {g:?}");
    assert!(g.caveats.iter().any(|c| c == "degraded_present"), "{:?}", g.caveats);
}
