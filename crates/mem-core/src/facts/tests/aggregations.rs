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
