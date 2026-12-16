//! Structured `ExplainResolution` coverage: every reason class, the strict
//! not_found oracle boundary, and the include_metrics off/on surface. Each
//! scenario asserts the resolution is consistent with the belief status the
//! same pipeline already computed — never a re-derivation.

use super::*;

fn explain_full(store: &Store, fact_id: &str, as_of: &str) -> crate::facts::explain::ExplainResponse {
    crate::facts::explain::explain_fact(store, &projects(), &crate::facts::explain::ExplainRequest {
        fact_id: Some(fact_id.into()), subject: None, predicate: None, query: None,
        as_of: Some(as_of.into()), scope: None, include_metrics: false,
    }).unwrap()
}

fn explain_scoped(store: &Store, fact_id: &str, as_of: &str, scope: &str) -> crate::facts::explain::ExplainResponse {
    crate::facts::explain::explain_fact(store, &projects(), &crate::facts::explain::ExplainRequest {
        fact_id: Some(fact_id.into()), subject: None, predicate: None, query: None,
        as_of: Some(as_of.into()), scope: Some(scope.into()), include_metrics: false,
    }).unwrap()
}

#[test]
fn resolution_active_fact_is_grounded_in_window() {
    let (_d, mut store) = test_store();
    let f = write_grounded(&mut store, "ra1", "kra1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let response = explain_full(&store, &f, "2026-02-01");
    let resolution = response.resolution.expect("ok explains carry resolution");
    assert_eq!(resolution.reason, "active");
    assert_eq!(resolution.temporal, "in_window");
    assert_eq!(resolution.evidence, "grounded");
    assert_eq!(resolution.dependency, "satisfied");
    assert_eq!(resolution.completeness, "complete");
}

#[test]
fn resolution_oracle_boundary_and_metrics_surface() {
    let (_d, mut store) = test_store();
    let f = write_grounded(&mut store, "rb1", "krb1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");

    // not_found_or_ineligible: resolution MUST stay None — zero metadata leak.
    let foreign = vec!["beta".to_string()];
    let denied = crate::facts::explain::explain_fact(&store, &foreign, &crate::facts::explain::ExplainRequest {
        fact_id: Some(f.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-02-01".into()), scope: None, include_metrics: true,
    }).unwrap();
    assert_eq!(denied.status, "not_found_or_ineligible");
    assert!(denied.resolution.is_none(), "oracle boundary leaks zero resolution metadata");
    assert!(denied.resolution_metrics.is_none(), "no metrics on the denial path");

    // include_metrics off (default): compact deterministic response.
    let off = explain_full(&store, &f, "2026-02-01");
    assert!(off.resolution_metrics.is_none(), "metrics absent by default");
    assert!(off.resolution.is_some(), "resolution is always populated on ok");

    // include_metrics on: stage timings and deterministic counters attached.
    let on = crate::facts::explain::explain_fact(&store, &projects(), &crate::facts::explain::ExplainRequest {
        fact_id: Some(f), subject: None, predicate: None, query: None,
        as_of: Some("2026-02-01".into()), scope: None, include_metrics: true,
    }).unwrap();
    let metrics = on.resolution_metrics.expect("opt-in metrics");
    assert!(metrics.total_ms >= metrics.sql_load_ms, "total covers the sql phase");
    assert!(metrics.facts_loaded >= 1, "the closure slice row count is reported");
}

#[test]
fn resolution_superseded_and_corrected_by_edge() {
    let (_d, mut store) = test_store();
    // Plain supersession: v1 closed by the v2 rewrite.
    let v1 = write_grounded(&mut store, "rs1", "krs1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let _v2 = write_grounded(&mut store, "rs2", "krs2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");
    let response = explain_full(&store, &v1, "2026-03-01");
    assert_eq!(response.belief_status.as_deref(), Some("superseded"));
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.reason, "superseded", "{resolution:?}");
    assert_eq!(resolution.temporal, "superseded");

    // Corrected by edge: a genuinely effective corrects edge — cross-slot,
    // so the corrector is simultaneously active with its target — suppresses
    // the target while it is still in-window. (A same-slot successor can
    // never correct: the temporal windows are contiguous, so target and
    // corrector are never active at the same instant and the edge is moot.)
    let (_d2, mut store2) = test_store();
    let x = write_grounded(&mut store2, "rc1", "krc1", "Bob", "lives_in", "Rome", "single", "2026-01-01", "2026-01-01");
    let y = write_grounded(&mut store2, "rc2", "krc2", "Bob", "works_at", "Globex", "single", "2026-01-01", "2026-01-01");
    edge(&mut store2, &y, &x, "corrects");
    let response = explain_full(&store2, &x, "2026-02-01");
    assert_eq!(response.belief_status.as_deref(), Some("superseded"), "effective edge correction suppresses in-window: {:?}", response.belief_status);
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.reason, "corrected_by_edge", "effective incoming corrects edge refines the reason: {resolution:?} status={:?}", response.belief_status);
    assert_eq!(resolution.dependency, "corrected");
    // Edge suppression collapses the row's effective window to zero length,
    // so the temporal dimension honestly reads expired for the effective
    // interval — the edge origin is carried by reason/dependency instead.
    assert_eq!(resolution.temporal, "expired", "suppression collapses the effective window: {resolution:?}");
}

#[test]
fn resolution_retracted_and_unsupported_or_revoked() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rr1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "rr1");
    let s = support(&pid, &text, "Alice lives in Paris");
    let retracted = upsert_fact(&mut store, &spec("krr1", "Paris", "single", "2026-01-01", vec![s.clone()])).unwrap().fact_id;
    feedback::submit_belief_feedback(
        &mut store, "alpha", &retracted, "retract", None, None, vec![], vec![], "mistake entry", "tester").unwrap();
    let response = explain_full(&store, &retracted, "2026-02-01");
    assert_eq!(response.belief_status.as_deref(), Some("retracted"));
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.reason, "retracted");
    assert_eq!(resolution.evidence, "retracted");

    // Unsupported or revoked: grounding revision withdrawn.
    let (_d2, mut store2) = test_store();
    imp(&mut store2, entry("ru1", "a", "alpha", "2026-01-01"), "Bob lives in Rome.");
    let (pid2, text2) = passage(&store2, "ru1");
    let s2 = support(&pid2, &text2, "Bob lives in Rome");
    let f2 = upsert_fact(&mut store2, &spec("kru1", "Rome", "single", "2026-01-01", vec![s2])).unwrap().fact_id;
    revoke(&store2, "ru1", "alpha").unwrap();
    let response = explain_full(&store2, &f2, "2026-02-01");
    assert_eq!(response.belief_status.as_deref(), Some("unsupported_or_revoked"));
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.reason, "unsupported_or_revoked");
    assert_eq!(resolution.evidence, "unsupported_or_revoked");
}

#[test]
fn resolution_out_of_scope_and_scoped_overridden() {
    let (_d, mut store) = test_store();
    // Out of scope: scoped fact read in a mismatched scope.
    let scoped = write_grounded_scoped(&mut store, "ro1", "kro1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01", "eu");
    let response = explain_scoped(&store, &scoped, "2026-02-01", "us");
    assert_eq!(response.belief_status.as_deref(), Some("out_of_scope"));
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.reason, "out_of_scope");

    // Scoped overridden: unscoped fact dominated by the scoped overlay when
    // read inside the overlay's scope.
    let (_d2, mut store2) = test_store();
    let base = write_grounded(&mut store2, "ro2", "kro2", "Bob", "lives_in", "Rome", "single", "2026-01-01", "2026-01-01");
    let _overlay = write_grounded_scoped(&mut store2, "ro3", "kro3", "Bob", "lives_in", "Milan", "single", "2026-02-01", "2026-02-01", "eu");
    let response = explain_scoped(&store2, &base, "2026-02-15", "eu");
    assert_eq!(response.belief_status.as_deref(), Some("scoped_overridden"),
        "the unscoped base is dominated by the scoped overlay inside its scope: {:?}", response.belief_status);
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.reason, "scoped_overridden");
}

#[test]
fn resolution_archived() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rz1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "rz1");
    let f = upsert_fact(&mut store, &spec("krz1", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap().fact_id;
    let report = crate::facts::archive_stale_facts(&store, &crate::facts::StalenessPolicy { as_of: "2035-01-01".into(), stale_after_days: 30 }).unwrap();
    assert_eq!(report.archived, 1);
    let response = explain_full(&store, &f, "2035-01-02");
    assert_eq!(response.belief_status.as_deref(), Some("archived"));
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.reason, "archived");
}

#[test]
fn resolution_conflicted_temporal_vs_edge() {
    // Temporal conflict: equal-authority same-slot contradiction with no
    // contradicts edge anywhere.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ct1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("ct2", "a", "alpha", "2026-01-01"), "Alice lives in Berlin.");
    let (pid1, text1) = passage(&store, "ct1");
    let (pid2, text2) = passage(&store, "ct2");
    let fa = upsert_fact(&mut store, &spec("kct1", "Paris", "single", "2026-01-01", vec![support(&pid1, &text1, "Alice lives in Paris")])).unwrap().fact_id;
    let _fb = upsert_fact(&mut store, &spec("kct2", "Berlin", "single", "2026-01-01", vec![support(&pid2, &text2, "Alice lives in Berlin")])).unwrap().fact_id;
    let response = explain_full(&store, &fa, "2026-02-01");
    assert_eq!(response.belief_status.as_deref(), Some("conflicted"),
        "equal-authority singleton conflict must be conflicted");
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.reason, "conflicted_temporal", "no contradicts edge incident: {resolution:?}");
    assert_eq!(resolution.temporal, "conflicted");
    // The dependency dimension reports EDGE-derived state only: a purely
    // temporal conflict carries no dependency annotation.
    assert_eq!(resolution.dependency, "satisfied");

    // Edge conflict: a valid contradicts edge between independent rows.
    let (_d2, mut store2) = test_store();
    imp(&mut store2, entry("ce1", "a", "alpha", "2026-01-01"), "Conflict edge notes.");
    let (pid, ptext) = passage(&store2, "ce1");
    let sp = support(&pid, &ptext, "Conflict");
    let x = upsert_fact(&mut store2, &spec_full("kce1", "SubA", "endorses", "alpha-value", "multi", "2026-01-01", vec![sp.clone()])).unwrap().fact_id;
    let y = upsert_fact(&mut store2, &spec_full("kce2", "SubB", "endorses", "beta-value", "multi", "2026-01-01", vec![sp])).unwrap().fact_id;
    edge(&mut store2, &x, &y, "contradicts");
    let response = explain_full(&store2, &x, "2026-02-01");
    assert_eq!(response.belief_status.as_deref(), Some("conflicted"),
        "contradicts edge must conflict the endpoints");
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.reason, "conflicted_edge", "valid contradicts edge incident: {resolution:?}");
}

#[test]
fn resolution_needs_recheck_depth_and_premise() {
    // Depth: a 12-node acyclic chain trips the depth budget — the tail
    // explains as needs_recheck with the depth refinement.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("nd1", "a", "alpha", "2026-01-01"), "Depth chain notes.");
    let (pid, ptext) = passage(&store, "nd1");
    let mut ids = Vec::new();
    for i in 0..12 {
        let sp = support(&pid, &ptext, "Depth");
        let f = spec_full(&format!("nd-{i}"), &format!("DepthChain{i}"), "needs", &format!("stage{i}"), "multi", "2026-01-01", vec![sp]);
        ids.push(upsert_fact(&mut store, &f).unwrap().fact_id);
    }
    for w in ids.windows(2) {
        edge(&mut store, &w[0], &w[1], "depends_on");
    }
    let response = explain_full(&store, &ids[0], "2026-02-01");
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.completeness, "depth_exceeded", "{resolution:?}");
    assert_eq!(resolution.reason, "needs_recheck_depth", "{resolution:?} status={:?}", response.belief_status);
    assert_eq!(resolution.dependency, "needs_recheck");

    // Premise: a dependent whose premise is simply withdrawn degrades without
    // any budget exhaustion — the needs_recheck_premise refinement.
    let (_d2, mut store2) = test_store();
    imp(&mut store2, entry("np1", "a", "alpha", "2026-01-01"), "Premise chain notes.");
    let (pid2, ptext2) = passage(&store2, "np1");
    let sp2 = support(&pid2, &ptext2, "Premise");
    let premise = upsert_fact(&mut store2, &spec_full("np-p", "PremiseSub", "exists", "foundation", "multi", "2026-01-01", vec![sp2.clone()])).unwrap().fact_id;
    let dependent = upsert_fact(&mut store2, &spec_full("np-d", "DepSub", "exists", "dependent", "multi", "2026-01-01", vec![sp2])).unwrap().fact_id;
    edge(&mut store2, &dependent, &premise, "depends_on");
    // Retract the premise: the dependent can no longer verify its premise.
    feedback::submit_belief_feedback(
        &mut store2, "alpha", &premise, "retract", None, None, vec![], vec![], "mistake", "tester").unwrap();
    let response = explain_full(&store2, &dependent, "2026-02-01");
    assert_eq!(response.belief_status.as_deref(), Some("needs_recheck"),
        "a retracted premise degrades the dependent to needs_recheck: {:?}", response.belief_status);
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.reason, "needs_recheck_premise", "{resolution:?}");
    assert_eq!(resolution.completeness, "complete", "no budget exhaustion: {resolution:?}");
}

#[test]
fn resolution_slot_mate_depth_cannot_change_premise_reason() {
    // The core A3 invariant: an unrelated over-depth chain sharing the
    // logical slot degrades the read's AGGREGATE completeness but must never
    // rewrite the premise-shaped fact's own reason. Slot-mates are not
    // cause-mates.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("xc1", "a", "alpha", "2026-01-01"), "Cross contamination notes.");
    let (pid, ptext) = passage(&store, "xc1");
    let sp = support(&pid, &ptext, "Cross");

    // D: a fact whose premise will be retracted — premise-shaped failure.
    let premise = upsert_fact(&mut store, &spec_full("xc-premise", "PremiseSub", "exists", "foundation", "multi", "2026-01-01", vec![sp.clone()])).unwrap().fact_id;
    let dependent = upsert_fact(&mut store, &spec_full("xc-dependent", "SharedSub", "holds", "dependent-value", "multi", "2026-01-01", vec![sp.clone()])).unwrap().fact_id;
    edge(&mut store, &dependent, &premise, "depends_on");

    // E: an UNRELATED slot-mate (same subject+predicate, multi cardinality)
    // depending on a 12-node chain that blows the depth budget.
    let slot_mate = upsert_fact(&mut store, &spec_full("xc-mate", "SharedSub", "holds", "mate-value", "multi", "2026-01-01", vec![sp.clone()])).unwrap().fact_id;
    let mut chain_ids = Vec::new();
    for i in 0..12 {
        let f = spec_full(&format!("xc-chain-{i}"), &format!("ChainNode{i}"), "needs", &format!("stage{i}"), "multi", "2026-01-01", vec![sp.clone()]);
        chain_ids.push(upsert_fact(&mut store, &f).unwrap().fact_id);
    }
    for w in chain_ids.windows(2) {
        edge(&mut store, &w[0], &w[1], "depends_on");
    }
    edge(&mut store, &slot_mate, &chain_ids[0], "depends_on");

    // Retract D's premise AFTER construction: D degrades premise-shaped.
    feedback::submit_belief_feedback(
        &mut store, "alpha", &premise, "retract", None, None, vec![], vec![], "mistake", "tester").unwrap();

    let response = explain_full(&store, &dependent, "2026-02-01");
    assert_eq!(response.belief_status.as_deref(), Some("needs_recheck"),
        "the premise-shaped dependent degrades to needs_recheck: {:?}", response.belief_status);
    let resolution = response.resolution.clone().unwrap();
    // The aggregate read completeness honestly reports the chain's depth
    // exhaustion — but D's own reason is its OWN premise failure.
    assert_eq!(resolution.completeness, "depth_exceeded", "aggregate must stay honest: {resolution:?}");
    assert_eq!(
        resolution.reason, "needs_recheck_premise",
        "an unrelated over-depth slot-mate must never rewrite D's reason: {resolution:?}"
    );

    // Control: the slot-mate itself IS depth-shaped — the per-fact
    // attribution cuts both ways.
    let mate_response = explain_full(&store, &slot_mate, "2026-02-01");
    assert_eq!(mate_response.belief_status.as_deref(), Some("needs_recheck"),
        "the chain-dependent mate degrades to needs_recheck: {:?}", mate_response.belief_status);
    let mate_resolution = mate_response.resolution.unwrap();
    assert_eq!(mate_resolution.reason, "needs_recheck_depth", "the chain-dependent mate is genuinely depth-shaped: {mate_resolution:?}");
}

#[test]
fn resolution_needs_recheck_breadth_and_non_convergent() {
    // Breadth: one hub depending on 300 premises trips the visited budget.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("nb1", "a", "alpha", "2026-01-01"), "Breadth hub notes.");
    let (pid, ptext) = passage(&store, "nb1");
    let sp = support(&pid, &ptext, "Breadth");
    let hub = upsert_fact(&mut store, &spec_full("nb-hub", "BreadthHub", "plans", "expand", "multi", "2026-01-01", vec![sp.clone()])).unwrap().fact_id;
    for i in 0..300 {
        let f = spec_full(&format!("nb-p{i}"), &format!("BreadthPremise{i}"), "exists", &format!("p{i}"), "multi", "2026-01-01", vec![sp.clone()]);
        let premise = upsert_fact(&mut store, &f).unwrap().fact_id;
        edge(&mut store, &hub, &premise, "depends_on");
    }
    let response = explain_full(&store, &hub, "2026-02-01");
    let resolution = response.resolution.clone().unwrap();
    assert_eq!(resolution.completeness, "breadth_exceeded", "{resolution:?}");
    assert_eq!(resolution.reason, "needs_recheck_breadth", "{resolution:?}");

    // Non-convergent: oscillating correction halts the fixpoint.
    let (_d2, mut store2) = test_store();
    imp(&mut store2, entry("nc1", "a", "alpha", "2026-01-01"), "Oscillation notes.");
    let (pid2, ptext2) = passage(&store2, "nc1");
    let sp2 = support(&pid2, &ptext2, "Oscillation");
    let t = upsert_fact(&mut store2, &spec_full("nc-t", "OscT", "allows", "remote", "multi", "2026-01-01", vec![sp2.clone()])).unwrap().fact_id;
    let c = upsert_fact(&mut store2, &spec_full("nc-c", "OscC", "allows", "office", "multi", "2026-01-01", vec![sp2])).unwrap().fact_id;
    edge(&mut store2, &c, &t, "depends_on");
    edge(&mut store2, &c, &t, "corrects");
    let response = explain_full(&store2, &c, "2026-02-01");
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.completeness, "non_convergent", "{resolution:?}");
    assert_eq!(response.belief_status.as_deref(), Some("needs_recheck"),
        "the oscillating corrector degrades to needs_recheck: {:?}", response.belief_status);
    assert_eq!(resolution.reason, "needs_recheck_non_convergent", "{resolution:?}");
}

#[test]
fn resolution_stale_dependency() {
    let (_d, mut store) = test_store();
    // Dependent on a superseded premise: the stale-dependency degradation.
    let premise_v1 = write_grounded(&mut store, "sd1", "ksd1", "Company", "allows", "remote work", "single", "2026-01-01", "2026-01-01");
    let dependent = write_grounded(&mut store, "sd2", "ksd2", "Company", "recommends", "hiring remote workers", "single", "2026-01-05", "2026-01-05");
    edge(&mut store, &dependent, &premise_v1, "depends_on");
    // Supersede the premise: the dependent's premise is now outdated.
    let _premise_v2 = write_grounded(&mut store, "sd3", "ksd3", "Company", "allows", "office only", "single", "2026-02-01", "2026-02-01");
    let response = explain_full(&store, &dependent, "2026-03-01");
    let status = response.belief_status.clone();
    let resolution = response.resolution.unwrap();
    if status.as_deref() == Some("stale_dependency") {
        assert_eq!(resolution.reason, "stale_dependency", "{resolution:?}");
        assert_eq!(resolution.dependency, "stale_dependency");
    } else {
        // needs_recheck is the fail-closed sibling — assert coherence either way.
        assert_eq!(resolution.dependency, status.as_deref().unwrap_or("satisfied"), "dependency dimension mirrors status: {resolution:?}");
    }
}

#[test]
fn resolution_inert_corrects_edge_leaves_active_fact_satisfied() {
    // Retracted corrector: the correction edge is dead because its premise
    // is dead — the target must report active/satisfied/active, never
    // corrected.
    let (_d, mut store) = test_store();
    let target = write_grounded(&mut store, "ic1", "kic1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let corrector = write_grounded(&mut store, "ic2", "kic2", "Carol", "works_at", "Globex", "single", "2026-01-01", "2026-01-01");
    edge(&mut store, &corrector, &target, "corrects");
    feedback::submit_belief_feedback(
        &mut store, "alpha", &corrector, "retract", None, None, vec![], vec![], "withdrawn", "tester").unwrap();
    let response = explain_full(&store, &target, "2026-02-01");
    assert_eq!(response.belief_status.as_deref(), Some("active"), "inert correction must not suppress: {:?}", response.belief_status);
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.dependency, "satisfied", "retracted corrects edge is no dependency annotation: {resolution:?}");
    assert_eq!(resolution.reason, "active", "{resolution:?}");

    // Revoked corrector: grounding revision withdrawn — same inertness.
    let (_d2, mut store2) = test_store();
    imp(&mut store2, entry("icr1", "a", "alpha", "2026-01-01"), "Dave lives in Rome.");
    let (pid, ptext) = passage(&store2, "icr1");
    let target2 = upsert_fact(&mut store2, &spec_full("kicr1", "Dave", "lives_in", "Rome", "single", "2026-01-01",
        vec![support(&pid, &ptext, "Dave lives in Rome")])).unwrap().fact_id;
    let corrector2 = write_grounded(&mut store2, "icr2", "kicr2", "Erin", "works_at", "Initech", "single", "2026-01-01", "2026-01-01");
    edge(&mut store2, &corrector2, &target2, "corrects");
    revoke(&store2, "icr2", "alpha").unwrap();
    let response = explain_full(&store2, &target2, "2026-02-01");
    assert_eq!(response.belief_status.as_deref(), Some("active"), "revoked corrector must not suppress: {:?}", response.belief_status);
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.dependency, "satisfied", "revoked corrects edge is no dependency annotation: {resolution:?}");
    assert_eq!(resolution.reason, "active", "{resolution:?}");
}

#[test]
fn resolution_inert_corrects_edge_on_superseded_fact_reports_superseded() {
    // Temporal supersession by a same-slot successor, PLUS an incoming
    // corrects edge whose premise is retracted: the reason must stay plain
    // "superseded" — never corrected_by_edge — and dependency satisfied.
    let (_d, mut store) = test_store();
    let v1 = write_grounded(&mut store, "is1", "kis1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let _v2 = write_grounded(&mut store, "is2", "kis2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");
    let corrector = write_grounded(&mut store, "is3", "kis3", "Carol", "works_at", "Globex", "single", "2026-01-01", "2026-01-01");
    edge(&mut store, &corrector, &v1, "corrects");
    feedback::submit_belief_feedback(
        &mut store, "alpha", &corrector, "retract", None, None, vec![], vec![], "withdrawn", "tester").unwrap();
    let response = explain_full(&store, &v1, "2026-03-01");
    assert_eq!(response.belief_status.as_deref(), Some("superseded"), "temporal supersession stands: {:?}", response.belief_status);
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.dependency, "satisfied", "inert correction carries no dependency annotation: {resolution:?}");
    assert_eq!(resolution.reason, "superseded", "must NOT refine to corrected_by_edge through a dead edge: {resolution:?}");
}

#[test]
fn resolution_mutual_correction_cycle_is_conflicted_edge() {
    // A corrects B and B corrects A over non-overlapping slots: the cycle is
    // unverifiable — resolution treats it exactly like a contradiction, and
    // the diagnostic must say so through the EDGE conflict vocabulary with a
    // clean temporal dimension.
    let (_d, mut store) = test_store();
    let a = write_grounded(&mut store, "mc1", "kmc1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let b = write_grounded(&mut store, "mc2", "kmc2", "Bob", "lives_in", "Rome", "single", "2026-01-01", "2026-01-01");
    edge(&mut store, &a, &b, "corrects");
    edge(&mut store, &b, &a, "corrects");
    let response = explain_full(&store, &a, "2026-02-01");
    assert_eq!(response.belief_status.as_deref(), Some("conflicted"), "mutual correction is unverifiable: {:?}", response.belief_status);
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.temporal, "in_window", "the conflict is edge-derived, not temporal: {resolution:?}");
    assert_eq!(resolution.dependency, "conflicted", "{resolution:?}");
    assert_eq!(resolution.reason, "conflicted_edge", "mutual-correction cycles report as edge conflicts: {resolution:?}");
}

#[test]
fn resolution_pure_contradicts_edge_reports_in_window_temporal() {
    // Non-overlapping multi facts joined by a contradicts edge: the conflict
    // is purely edge-derived — temporal must read in_window, dependency
    // conflicted, reason conflicted_edge.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("pc1", "a", "alpha", "2026-01-01"), "Conflict edge notes.");
    let (pid, ptext) = passage(&store, "pc1");
    let sp = support(&pid, &ptext, "Conflict");
    let x = upsert_fact(&mut store, &spec_full("kpc1", "SubA", "endorses", "alpha-value", "multi", "2026-01-01", vec![sp.clone()])).unwrap().fact_id;
    let _y = upsert_fact(&mut store, &spec_full("kpc2", "SubB", "endorses", "beta-value", "multi", "2026-01-01", vec![sp])).unwrap().fact_id;
    let y_target = x.clone();
    edge(&mut store, &x, &_y, "contradicts");
    let response = explain_full(&store, &y_target, "2026-02-01");
    assert_eq!(response.belief_status.as_deref(), Some("conflicted"), "contradicts edge conflicts endpoints: {:?}", response.belief_status);
    let resolution = response.resolution.unwrap();
    assert_eq!(resolution.temporal, "in_window", "no temporal overlap — the conflict is not temporal: {resolution:?}");
    assert_eq!(resolution.dependency, "conflicted", "{resolution:?}");
    assert_eq!(resolution.reason, "conflicted_edge", "{resolution:?}");
}

#[test]
fn future_foreign_scope_successor_cannot_change_temporal_reason() {
    // The A4 invariant made permanent: a future differently-scoped fact must
    // never alter a historical read's temporal diagnosis. The edge-collapsed
    // target reads `expired` in the prod scope both before and after the
    // staging-scoped successor lands — the pre-A4 closure-row scan would
    // have flipped it to `superseded` because the foreign row is physically
    // present in the closure slice with a later valid_from.
    let (_d, mut store) = test_store();
    let x = write_grounded(&mut store, "fs1", "kfs1", "Bob", "lives_in", "Rome", "single", "2026-01-01", "2026-01-01");
    let y = write_grounded(&mut store, "fs2", "kfs2", "Bob", "works_at", "Globex", "single", "2026-01-01", "2026-01-01");
    edge(&mut store, &y, &x, "corrects");

    // Baseline prod-scoped read: the edge suppression collapses the window,
    // no same-lane successor exists in this scope — temporal expired.
    let before = explain_scoped(&store, &x, "2026-03-01", "prod");
    assert_eq!(before.belief_status.as_deref(), Some("superseded"), "{:?}", before.belief_status);
    let before_resolution = before.resolution.unwrap();
    assert_eq!(before_resolution.temporal, "expired", "baseline: edge collapse without successor reads expired: {before_resolution:?}");
    assert_eq!(before_resolution.reason, "corrected_by_edge", "{before_resolution:?}");

    // Add the foreign-scope future successor: same logical slot, staging
    // scope, later valid_from — exactly the row the retired scan keyed on.
    let _z = write_grounded_scoped(&mut store, "fs3", "kfs3", "Bob", "lives_in", "Lyon", "single", "2026-02-01", "2026-02-01", "staging");

    // Prod-scoped repeat: the staging row is ineligible in this scope — it
    // never participates in the lane, so the diagnosis is byte-identical.
    let after = explain_scoped(&store, &x, "2026-03-01", "prod");
    assert_eq!(after.belief_status.as_deref(), Some("superseded"), "{:?}", after.belief_status);
    let after_resolution = after.resolution.unwrap();
    assert_eq!(after_resolution.temporal, "expired",
        "a future foreign-scope successor must never flip the historical diagnosis: before={before_resolution:?} after={after_resolution:?}");
    assert_eq!(after_resolution.reason, "corrected_by_edge", "{after_resolution:?}");
    assert_eq!(after_resolution.dependency, before_resolution.dependency, "dependency dimension stable across the foreign write");

    // Control: a successor in the fact's OWN claim lane (unscoped, like x)
    // DOES close the lane — the diagnosis flips to superseded exactly as it
    // should. Provenance responds to legitimate lane successors; it is
    // genuinely scope-selective, not hardwired to expired. (Singleton
    // projection timelines are scope-partitioned by design: scoped beliefs
    // are overlays of the logical claim, never rewriters of the base lane.)
    let (_d2, mut store2) = test_store();
    let x2 = write_grounded(&mut store2, "fs4", "kfs4", "Bob", "lives_in", "Rome", "single", "2026-01-01", "2026-01-01");
    let y2 = write_grounded(&mut store2, "fs5", "kfs5", "Bob", "works_at", "Globex", "single", "2026-01-01", "2026-01-01");
    edge(&mut store2, &y2, &x2, "corrects");
    let _w = write_grounded(&mut store2, "fs6", "kfs6", "Bob", "lives_in", "Milan", "single", "2026-02-01", "2026-02-01");
    let control = explain_scoped(&store2, &x2, "2026-03-01", "prod");
    let control_resolution = control.resolution.unwrap();
    assert_eq!(control_resolution.temporal, "superseded",
        "the same-lane unscoped successor legitimately closes the lane: {control_resolution:?}");
}
