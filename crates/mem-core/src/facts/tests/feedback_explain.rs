use super::*;

#[test]
fn ranking_feedback_clamps_bias_and_never_changes_truth() {
    let (_d, mut store) = test_store();
    let paris = write_grounded(&mut store, "rf1", "krf1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    // Repeated helpful signals squash into the hard +4.5 clamp.
    for _ in 0..6 {
        ranking(&mut store, &paris, "helpful");
    }
    let receipt = ranking(&mut store, &paris, "helpful");
    assert_eq!(receipt.bias, Some(4.5), "bias clamped at +4.5");
    for _ in 0..10 {
        ranking(&mut store, &paris, "irrelevant");
    }
    let receipt = ranking(&mut store, &paris, "irrelevant");
    assert_eq!(receipt.bias, Some(-4.5), "bias clamped at -4.5");

    // Supersede Paris: feedback on the superseded fact cannot resurrect it.
    write_grounded(&mut store, "rf2", "krf2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");
    for _ in 0..6 {
        ranking(&mut store, &paris, "helpful");
    }
    let rows = fact_statuses(&store, "Alice lives", "2026-03-01", false);
    assert!(!rows.iter().any(|(o, s)| o == "Paris" && s == "active"),
        "positive bias never resurrects a superseded belief: {rows:?}");
    assert!(rows.iter().any(|(o, s)| o == "Berlin" && s == "active"), "current truth unaffected: {rows:?}");

    // Revoke the fact entirely: still invisible under maximal positive bias.
    revoke(&store, "rf2", "alpha").unwrap();
    let rows = fact_statuses(&store, "Alice lives", "2026-03-01", false);
    assert!(rows.is_empty() || !rows.iter().any(|(o, _)| o == "Berlin"), "revoked stays hidden: {rows:?}");
}


#[test]
fn belief_feedback_rejects_ungrounded_and_retract_withdraws_then_restores() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("bf1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "bf1");
    let s = support(&pid, &text, "Alice lives in Paris");
    let f = spec("kbf1", "Paris", "single", "2026-01-01", vec![s.clone()]);
    let fact_id = upsert_fact(&mut store, &f).unwrap().fact_id;

    // Ungrounded confirm/correct/dispute are rejected before any mutation.
    for action in ["confirm", "correct", "dispute"] {
        let result = feedback::submit_belief_feedback(
            &mut store, "alpha", &fact_id, action, Some("Lyon"), Some("2026-02-01"), vec![], vec![], "test", "tester");
        assert!(result.is_err(), "ungrounded {action} rejected");
    }
    // Grounded confirm folds a fresh dated assertion into the same fact.
    let receipt = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "confirm", None, Some("2026-01-15"), vec![s.clone()], vec![], "test", "tester").unwrap();
    assert_eq!(receipt.fact_id.as_deref(), Some(fact_id.as_str()), "confirm folds into same fact");

    // Retract withdraws the fact from reads immediately.
    let receipt = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "retract", None, None, vec![], vec![], "mistake entry", "tester").unwrap();
    assert_eq!(receipt.status, "retracted");
    let rows = fact_statuses(&store, "Alice Paris", "2026-01-20", false);
    assert!(rows.is_empty() || !rows.iter().any(|(o, _)| o == "Paris"), "retracted withdrawn: {rows:?}");

    // Restoration: a fresh grounded merge lifts the retraction.
    let f2 = spec("kbf1-restore", "Paris", "single", "2026-01-18", vec![s]);
    let merged = upsert_fact(&mut store, &f2).unwrap();
    assert_eq!(merged.fact_id, fact_id, "merge folds into the retracted fact");
    let rows = fact_statuses(&store, "Alice Paris", "2026-01-20", false);
    assert!(rows.iter().any(|(o, st)| o == "Paris" && st == "active"), "restored by grounded merge: {rows:?}");
}


#[test]
fn belief_feedback_correct_and_dispute_enter_temporal_truth_maintenance() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("cf1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Lyon.");
    let (pid, text) = passage(&store, "cf1");
    let sparis = support(&pid, &text, "Alice lives in Paris");
    let slyon = support(&pid, &text, "Alice lives in Lyon");
    let f = spec("kcf1", "Paris", "single", "2026-01-01", vec![sparis]);
    let fact_id = upsert_fact(&mut store, &f).unwrap().fact_id;

    // correct: writes the corrected value with grounded evidence plus a corrects edge.
    let receipt = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "correct", Some("Lyon"), Some("2026-02-01"), vec![slyon.clone()], vec![], "typo", "tester").unwrap();
    assert!(receipt.edge_id.is_some(), "correct records corrects edge");
    assert_ne!(receipt.fact_id.as_deref(), Some(fact_id.as_str()), "correction is a new fact");
    let rows = fact_statuses(&store, "Alice", "2026-02-15", false);
    assert!(rows.iter().any(|(o, _)| o == "Lyon"), "corrected value active: {rows:?}");

    // dispute: a grounded competing claim forces conflicting evidence.
    let (_d2, mut store) = test_store();
    imp(&mut store, entry("cf2", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Lyon.");
    let (pid, text) = passage(&store, "cf2");
    let sparis = support(&pid, &text, "Alice lives in Paris");
    let slyon = support(&pid, &text, "Alice lives in Lyon");
    let f = spec("kcf2", "Paris", "single", "2026-01-01", vec![sparis]);
    let fact_id = upsert_fact(&mut store, &f).unwrap().fact_id;
    feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "dispute", Some("Lyon"), Some("2026-01-01"), vec![slyon], vec![], "i disagree", "tester").unwrap();
    let response = search_facts(&store, &projects(), "Alice Paris Lyon", "2026-01-20", "", false, 50).unwrap();
    assert_eq!(response.status, "conflicting_evidence", "dispute forces conflict: {}", response.status);
}


#[test]
fn low_authority_feedback_cannot_overwrite_higher_authority_owner_belief() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("la1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Lyon.");
    let (pid, text) = passage(&store, "la1");
    let sparis = support(&pid, &text, "Alice lives in Paris");
    let slyon = support(&pid, &text, "Alice lives in Lyon");
    // Owner belief written with elevated authority.
    let mut f = spec("kla1", "Paris", "single", "2026-01-01", vec![sparis]);
    f.authority = 5;
    let fact_id = upsert_fact(&mut store, &f).unwrap().fact_id;
    // Feedback corrections always carry authority 0. Even backdated to the
    // exact same instant, the injection loses the authority contest outright:
    // it does not even surface as a conflict.
    feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "correct", Some("Lyon"), Some("2026-01-01"), vec![slyon], vec![], "injection", "tester").unwrap();
    let rows = fact_statuses(&store, "Alice", "2026-01-20", false);
    assert!(rows.iter().any(|(o, st)| o == "Paris" && st == "active"), "owner belief stands: {rows:?}");
    assert!(!rows.iter().any(|(o, _)| o == "Lyon"), "low-authority injection invisible: {rows:?}");
    let response = search_facts(&store, &projects(), "Alice Paris Lyon", "2026-01-20", "", false, 50).unwrap();
    assert_eq!(response.status, "ok", "no conflict from the losing injection: {}", response.status);
}


#[test]
fn explain_reports_truth_pipeline_state_and_denies_foreign_projects() {
    let (_d, mut store) = test_store();
    write_grounded(&mut store, "ex1", "kex1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "ex2", "kex2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");
    let paris_id = crate::facts::fact_id_for("alpha", "kex1");

    // Superseded premise: explains status, replacement pairing and citations.
    let response = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(paris_id.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-03-01".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert_eq!(response.status, "ok");
    assert_eq!(response.belief_status.as_deref(), Some("superseded"), "{response:?}");
    assert_eq!(response.stale_premise_alerts.len(), 1, "alert pairing surfaced");
    assert!(!response.assertions.is_empty(), "eligible assertions listed");
    assert!(!response.support_groups.is_empty(), "support group breakdown present");

    // The current belief explains as active.
    let berlin_id = crate::facts::fact_id_for("alpha", "kex2");
    let response = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(berlin_id), subject: None, predicate: None, query: None,
        as_of: Some("2026-03-01".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert_eq!(response.belief_status.as_deref(), Some("active"));

    // Subject+predicate lookup finds the same fact as direct id lookup.
    let by_name = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: None, subject: Some("Alice".into()), predicate: Some("lives_in".into()), query: None,
        as_of: Some("2026-03-01".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert_eq!(by_name.status, "ok");

    // Oracle-free denial: foreign project callers get the uniform response
    // even though the fact exists.
    let foreign = vec!["beta".to_string()];
    let denied = explain::explain_fact(&store, &foreign, &explain::ExplainRequest {
        fact_id: Some(paris_id.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-03-01".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert_eq!(denied.status, "not_found_or_ineligible");
    assert!(denied.belief_status.is_none() && denied.assertions.is_empty() && denied.edges.is_empty(),
        "zero metadata leak: {denied:?}");
    // Missing facts are indistinguishable.
    let missing = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some("fact-does-not-exist".into()), subject: None, predicate: None, query: None,
        as_of: Some("2026-03-01".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert_eq!(missing.status, denied.status);
    assert_eq!(missing.belief_status, denied.belief_status);
}


// ---------- Hardening commit: C2/C3/C4/C5 regression tests ----------


/// C3(a): retracting premise P flips a depends_on dependent to
/// needs_recheck, and restoring P through a grounded merge recovers D.
#[test]
fn retracting_premise_flips_dependent_and_restore_recovers() {
    let (_d, mut store) = test_store();
    let premise = write_grounded(&mut store, "rp1", "krp1", "Company", "policy_remote_work", "allows remote work",
        "single", "2026-01-01", "2026-01-01");
    let dependent = write_grounded(&mut store, "rd1", "krd1", "Company", "hiring_recommendation", "hire remote workers",
        "single", "2026-01-05", "2026-01-05");
    edge(&mut store, &dependent, &premise, "depends_on");

    let rows = fact_statuses(&store, "Company hire", "2026-01-20", false);
    assert!(rows.iter().any(|(o, s)| o == "hire remote workers" && s == "active"), "baseline: {rows:?}");

    // Retract the premise: the dependent must degrade even though the
    // premise's underlying evidence was never revoked.
    feedback::submit_belief_feedback(
        &mut store, "alpha", &premise, "retract", None, None, vec![], vec![], "policy withdrawn", "tester").unwrap();
    let rows = fact_statuses(&store, "Company hire", "2026-01-20", true);
    assert!(rows.iter().any(|(o, s)| o == "hire remote workers" && s == "needs_recheck"),
        "dependent needs_recheck after premise retraction: {rows:?}");
    assert!(!rows.iter().any(|(o, s)| o == "hire remote workers" && s == "active"),
        "dependent never active while premise retracted: {rows:?}");

    // Restoration: a fresh grounded merge into the retracted premise lifts
    // the retraction, and the dependent recovers to active.
    imp(&mut store, entry("rp1b", "a", "alpha", "2026-01-18"), "Company allows remote work.");
    let (pid, text) = passage(&store, "rp1b");
    let s = support(&pid, &text, "Company allows remote work");
    let f = spec_full("krp1b", "Company", "policy_remote_work", "allows remote work", "single", "2026-01-18", vec![s]);
    let merged = upsert_fact(&mut store, &f).unwrap();
    assert_eq!(merged.fact_id, premise, "merge folds into the retracted premise");
    let rows = fact_statuses(&store, "Company hire", "2026-01-20", false);
    assert!(rows.iter().any(|(o, s)| o == "hire remote workers" && s == "active"),
        "dependent recovers after premise restoration: {rows:?}");
}


/// C3(b): retracting a corrects fact restores the previously suppressed
/// target.
#[test]
fn retracting_correction_restores_suppressed_target() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rc1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Lyon.");
    let (pid, text) = passage(&store, "rc1");
    let sparis = support(&pid, &text, "Alice lives in Paris");
    let slyon = support(&pid, &text, "Alice lives in Lyon");
    let target = upsert_fact(&mut store, &spec("krc1", "Paris", "single", "2026-01-01", vec![sparis])).unwrap().fact_id;
    let receipt = feedback::submit_belief_feedback(
        &mut store, "alpha", &target, "correct", Some("Lyon"), Some("2026-02-01"), vec![slyon], vec![], "typo", "tester").unwrap();
    let correction = receipt.fact_id.unwrap();

    let rows = fact_statuses(&store, "Alice", "2026-02-15", true);
    // Correction suppression is total: the corrected target is collapsed at
    // every as_of while the correction stands.
    assert!(!rows.iter().any(|(o, s)| o == "Paris" && s == "active"), "target suppressed: {rows:?}");
    assert!(rows.iter().any(|(o, s)| o == "Lyon" && s == "active"), "correction active: {rows:?}");

    // Retract the correction: the target must heal back to visibility.
    feedback::submit_belief_feedback(
        &mut store, "alpha", &correction, "retract", None, None, vec![], vec![], "correction was wrong", "tester").unwrap();
    let rows = fact_statuses(&store, "Alice", "2026-02-15", false);
    assert!(rows.iter().any(|(o, s)| o == "Paris" && s == "active"), "target restored: {rows:?}");
    assert!(!rows.iter().any(|(o, _)| o == "Lyon"), "retracted correction withdrawn: {rows:?}");
}


/// C3(c): retracting one side of a contradicts edge clears conflicted on
/// the surviving side.
#[test]
fn retracting_contradiction_side_clears_survivor() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rx1", "a", "alpha", "2026-01-01"), "Project Alpha is on time.");
    imp(&mut store, entry("rx2", "a", "alpha", "2026-01-02"), "Project Alpha is delayed.");
    let (pid1, text1) = passage(&store, "rx1");
    let (pid2, text2) = passage(&store, "rx2");
    let s1 = support(&pid1, &text1, "Project Alpha is on time");
    let s2 = support(&pid2, &text2, "Project Alpha is delayed");
    let f1 = upsert_fact(&mut store, &spec_full("krx1", "Project Alpha", "schedule_status", "on time", "multi", "2026-01-01", vec![s1])).unwrap().fact_id;
    let f2 = upsert_fact(&mut store, &spec_full("krx2", "Project Alpha", "schedule_status", "delayed", "multi", "2026-01-02", vec![s2])).unwrap().fact_id;
    edge(&mut store, &f1, &f2, "contradicts");

    let rows = fact_statuses(&store, "Project Alpha", "2026-01-20", false);
    assert!(rows.iter().any(|(o, s)| o == "on time" && s == "conflicted"), "f1 conflicted: {rows:?}");
    assert!(rows.iter().any(|(o, s)| o == "delayed" && s == "conflicted"), "f2 conflicted: {rows:?}");

    feedback::submit_belief_feedback(
        &mut store, "alpha", &f2, "retract", None, None, vec![], vec![], "wrong source", "tester").unwrap();
    let rows = fact_statuses(&store, "Project Alpha", "2026-01-20", false);
    assert!(rows.iter().any(|(o, s)| o == "on time" && s == "active"), "survivor clears conflicted: {rows:?}");
    assert!(!rows.iter().any(|(o, _)| o == "delayed"), "retracted side withdrawn: {rows:?}");
}


/// C3(d): retracting a superseding singleton F2 (Feb Berlin) restores F1
/// (Jan Paris) at as_of February.
#[test]
fn retracting_superseding_singleton_restores_predecessor() {
    let (_d, mut store) = test_store();
    write_grounded(&mut store, "rs1", "krs1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let f2 = write_grounded(&mut store, "rs2", "krs2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");

    let rows = fact_statuses(&store, "Alice", "2026-02-15", false);
    assert!(rows.iter().any(|(o, s)| o == "Berlin" && s == "active"), "berlin active: {rows:?}");
    assert!(!rows.iter().any(|(o, s)| o == "Paris" && s == "active"), "paris superseded: {rows:?}");

    feedback::submit_belief_feedback(
        &mut store, "alpha", &f2, "retract", None, None, vec![], vec![], "mistake", "tester").unwrap();
    let rows = fact_statuses(&store, "Alice", "2026-02-15", false);
    assert!(rows.iter().any(|(o, s)| o == "Paris" && s == "active"), "paris restored at feb as_of: {rows:?}");
    assert!(!rows.iter().any(|(o, _)| o == "Berlin"), "retracted superseder withdrawn: {rows:?}");
}


/// C6(i): two projects each grounding (Alice, lives_in) — a caller explains
/// their OWN project's active fact; the foreign project's row never shadows
/// it through the subject+predicate lookup.
#[test]
fn explain_subject_lookup_never_shadowed_by_foreign_project() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("xo-a", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "xo-a");
    let s = support(&pid, &text, "Alice lives in Paris");
    let own = upsert_fact(&mut store, &spec("kxo-own", "Paris", "single", "2026-01-01", vec![s])).unwrap().fact_id;

    // Foreign project beta writes the same subject/predicate pair.
    imp(&mut store, entry("xo-b", "a", "beta", "2026-01-01"), "Alice lives in Rome.");
    let (pidb, textb) = passage(&store, "xo-b");
    let sb = support(&pidb, &textb, "Alice lives in Rome");
    let mut foreign_spec = spec("kxo-foreign", "Rome", "single", "2026-01-01", vec![sb]);
    foreign_spec.project = "beta".into();
    upsert_fact(&mut store, &foreign_spec).unwrap();

    let response = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: None, subject: Some("Alice".into()), predicate: Some("lives_in".into()), query: None,
        as_of: Some("2026-01-15".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert_eq!(response.status, "ok");
    assert_eq!(response.fact_id.as_deref(), Some(own.as_str()),
        "caller-visible own row wins, never the foreign row: {response:?}");
}


/// C6(i) second half: an older superseded row never shadows the active row
/// in subject+predicate lookup.
#[test]
fn explain_subject_lookup_prefers_active_over_superseded() {
    let (_d, mut store) = test_store();
    write_grounded(&mut store, "xs1", "kxs1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let berlin = write_grounded(&mut store, "xs2", "kxs2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");
    let response = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: None, subject: Some("Alice".into()), predicate: Some("lives_in".into()), query: None,
        as_of: Some("2026-02-15".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert_eq!(response.fact_id.as_deref(), Some(berlin.as_str()),
        "active row shadows superseded history: {response:?}");
    assert_eq!(response.belief_status.as_deref(), Some("active"));
}


/// C6(ii): scoped-overlay dominance reports scoped_overridden exactly as
/// search and profiles resolve it.
#[test]
fn explain_reports_scoped_overridden_for_dominated_base() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("xso", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "xso");
    let base_id = upsert_fact(&mut store, &spec("kxso-base", "Paris", "single", "2026-01-01",
        vec![support(&pid, &text, "Alice lives in Paris")])).unwrap().fact_id;
    let mut correction = spec("kxso-prod", "Berlin", "single", "2026-02-01",
        vec![support(&pid, &text, "Alice lives in Berlin")]);
    correction.scope = "prod".into();
    upsert_fact(&mut store, &correction).unwrap();

    // Unscoped read: the base belief is plainly active.
    let unscoped = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(base_id.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-02-15".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert_eq!(unscoped.belief_status.as_deref(), Some("active"), "{unscoped:?}");

    // Scoped read: the prod correction overlays the base — same dominance
    // outcome as search_facts — so explain reports scoped_overridden.
    let scoped = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(base_id.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-02-15".into()), scope: Some("prod".into()),
            include_metrics: false,
    }).unwrap();
    assert_eq!(scoped.belief_status.as_deref(), Some("scoped_overridden"), "{scoped:?}");
}


/// C6(iii): edge reports are caller-visible only when the edge belongs to a
/// caller project OR the edge is valid and BOTH endpoints carry
/// caller-visible evidence — revoked endpoint evidence hides the edge from
/// non-owners while owners keep full visibility.
#[test]
fn explain_edge_reports_respect_caller_visibility() {
    let (_d, mut store) = test_store();
    // Both facts grounded in PUBLIC revisions: a beta caller sees the facts
    // through shared evidence without owning anything.
    imp(&mut store, entry("xe1", "a", "public", "2026-01-01"), "Company allows remote work.");
    let (pid1, text1) = passage(&store, "xe1");
    let s1 = support(&pid1, &text1, "Company allows remote work");
    let f1 = upsert_fact(&mut store, &spec_full("kxe1", "Company", "policy_remote_work", "allows remote work",
        "single", "2026-01-01", vec![s1])).unwrap().fact_id;
    imp(&mut store, entry("xe2", "a", "public", "2026-01-05"), "Company hire remote workers.");
    let (pid2, text2) = passage(&store, "xe2");
    let s2 = support(&pid2, &text2, "Company hire remote workers");
    let f2 = upsert_fact(&mut store, &spec_full("kxe2", "Company", "hiring_recommendation", "hire remote workers",
        "single", "2026-01-05", vec![s2])).unwrap().fact_id;
    edge(&mut store, &f2, &f1, "depends_on");

    // Non-owner with shared support visibility sees the valid edge.
    let beta = vec!["beta".to_string()];
    let shared = explain::explain_fact(&store, &beta, &explain::ExplainRequest {
        fact_id: Some(f2.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-20".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert_eq!(shared.status, "ok", "shared support makes the fact explainable: {shared:?}");
    assert_eq!(shared.edges.len(), 1, "valid edge with both endpoints visible: {:?}", shared.edges);

    // Revoke the premise's evidence: the premise no longer carries
    // caller-visible citations, so the non-owner must see ZERO edges —
    // revoked endpoint identifiers never leak.
    revoke(&store, "xe1", "public").unwrap();
    let hidden = explain::explain_fact(&store, &beta, &explain::ExplainRequest {
        fact_id: Some(f2.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-20".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert!(hidden.edges.is_empty(), "non-owner sees no edge once an endpoint loses shared evidence: {:?}", hidden.edges);

    // The owner still sees the edge — full diagnostics for their own project.
    let owned = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(f2.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-20".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert_eq!(owned.edges.len(), 1, "owner visibility unaffected: {:?}", owned.edges);
}


/// C6(e): explain without fact coordinates is a honest 400, never a silent
/// ignore of the query field.
#[test]
fn explain_rejects_targetless_requests() {
    let (_d, store) = test_store();
    let result = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: None, subject: None, predicate: None, query: Some("where does alice live".into()),
        as_of: Some("2026-01-20".into()), scope: None,
            include_metrics: false,
    });
    assert!(matches!(result, Err(StoreError::InvalidFact { .. })), "query-only is a 400: {result:?}");
    let partial = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: None, subject: Some("Alice".into()), predicate: None, query: None,
        as_of: Some("2026-01-20".into()), scope: None,
            include_metrics: false,
    });
    assert!(matches!(partial, Err(StoreError::InvalidFact { .. })), "incomplete pair is a 400");
}


/// C8(a): belief feedback idempotency keys cover support_groups — two
/// confirms differing only in conjunctive evidence are distinct writes,
/// exact replays collapse.
#[test]
fn feedback_idempotency_covers_support_groups() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("fg1", "a", "alpha", "2026-01-01"), "Alice has a dog.");
    imp(&mut store, entry("fg2", "a", "alpha", "2026-01-01"), "Alice has a cat.");
    let (pid1, text1) = passage(&store, "fg1");
    let (pid2, text2) = passage(&store, "fg2");
    let sa = support(&pid1, &text1, "Alice has a dog");
    let sb = support(&pid2, &text2, "Alice has a cat");
    let fact_id = upsert_fact(&mut store, &spec("kfg1", "Paris", "single", "2026-01-01", vec![sa.clone()])).unwrap().fact_id;

    // Confirm with conjunctive group [A,B].
    let first = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "confirm", None, Some("2026-01-10"), vec![], vec![vec![sa.clone(), sb.clone()]], "joint", "tester").unwrap();
    // Exact replay collapses to the same write.
    let replay = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "confirm", None, Some("2026-01-10"), vec![], vec![vec![sa.clone(), sb.clone()]], "joint", "tester").unwrap();
    assert_eq!(first.fact_id, replay.fact_id, "exact replay folds into the same fact");
    let assertions_after_replay = count(&store, &format!(
        "SELECT COUNT(*) FROM fact_assertions WHERE fact_id = '{}'", first.fact_id.as_deref().unwrap_or(&fact_id)));

    // Same fact, same valid_from, but different conjunctive evidence: a
    // DISTINCT write, never an idempotency collision.
    let distinct = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "confirm", None, Some("2026-01-10"), vec![], vec![vec![sa.clone()]], "solo", "tester").unwrap();
    let assertions_after_distinct = count(&store, &format!(
        "SELECT COUNT(*) FROM fact_assertions WHERE fact_id = '{}'", first.fact_id.as_deref().unwrap_or(&fact_id)));
    assert!(assertions_after_distinct > assertions_after_replay,
        "distinct support_groups produce distinct writes: {assertions_after_replay} -> {assertions_after_distinct}");
    let _ = distinct;
}


/// C8(b): confirming an episodic fact preserves fact_semantics — the merge
/// never inserts a stray membership-shaped row.
#[test]
fn confirm_on_episode_preserves_fact_semantics() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ep1", "a", "alpha", "2026-01-01"), "Alice visited Rome.");
    let (pid, text) = passage(&store, "ep1");
    let s = support(&pid, &text, "Alice visited Rome");
    let mut f = spec("kep1", "Rome", "multi", "2026-01-01", vec![s.clone()]);
    f.predicate = "visited".into();
    f.fact_semantics = "episode".into();
    let fact_id = upsert_fact(&mut store, &f).unwrap().fact_id;
    let semantics: String = store.conn.query_row(
        "SELECT fact_semantics FROM facts WHERE fact_id = ?1", params![fact_id], |r| r.get(0)).unwrap();
    assert_eq!(semantics, "episode", "write records episode semantics");

    // Same-time corroboration of the SAME episode must merge into the
    // episodic row — before the fix the confirm carried default membership
    // semantics, so the semantics boundary made a merge impossible and a
    // stray membership-shaped row appeared instead.
    feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "confirm", None, Some("2026-01-01"), vec![s], vec![], "corroborate", "tester").unwrap();
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1, "confirm merges, never inserts a stray row");
    let semantics: String = store.conn.query_row(
        "SELECT fact_semantics FROM facts WHERE fact_id = ?1", params![fact_id], |r| r.get(0)).unwrap();
    assert_eq!(semantics, "episode", "semantics preserved through confirm");
}


/// C8(c): passage ranking feedback is rejected honestly.
#[test]
fn ranking_feedback_rejects_passage_target_kind() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rk1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let result = feedback::submit_ranking_feedback(
        &mut store, "alpha", "passage", "rk1#p1", "helpful", "", "tester");
    assert!(matches!(result, Err(StoreError::InvalidFact { ref detail }) if detail.contains("target_kind 'fact' only")),
        "passage rejected: {result:?}");
}


// ---------- Second hardening round: D1/D2/D3/D5 regression tests ----------


/// D5: explaining a fact whose scope is incompatible with the read scope
/// reports out_of_scope rather than contradicting search visibility.
#[test]
fn explain_reports_out_of_scope_for_incompatible_scope() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("os1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "os1");
    let mut w = spec("kos1", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    w.scope = "staging".into();
    let fact_id = upsert_fact(&mut store, &w).unwrap().fact_id;

    let response = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(fact_id.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: Some("prod".into()),
            include_metrics: false,
    }).unwrap();
    assert_eq!(response.belief_status.as_deref(), Some("out_of_scope"), "{response:?}");

    // In its own scope the same fact explains normally.
    let response = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(fact_id), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: Some("staging".into()),
            include_metrics: false,
    }).unwrap();
    assert_eq!(response.belief_status.as_deref(), Some("active"), "{response:?}");
}


// ---------- R-round regression tests: graph composition, atomicity, scale ----------


/// Regression 4: belief feedback is atomic — a simulated SQLite failure on
/// the audit insert AND on the edge insert rolls back everything: zero new
/// facts, zero assertions, zero edges, zero feedback audit rows.
#[test]
fn belief_feedback_correct_is_atomic_across_writes() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("at1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Lyon.");
    let (pid, text) = passage(&store, "at1");
    let sparis = support(&pid, &text, "Alice lives in Paris");
    let slyon = support(&pid, &text, "Alice lives in Lyon");
    let fact_id = upsert_fact(&mut store, &spec("kat1", "Paris", "single", "2026-01-01", vec![sparis])).unwrap().fact_id;

    let counts = |store: &Store| -> (i64, i64, i64, i64) {
        (count(store, "SELECT COUNT(*) FROM facts"),
         count(store, "SELECT COUNT(*) FROM fact_assertions"),
         count(store, "SELECT COUNT(*) FROM fact_edges"),
         count(store, "SELECT COUNT(*) FROM audit_events WHERE event = 'feedback'"))
    };
    let before = counts(&store);

    // Failure on the audit insert rolls back fact + assertion + edge.
    store.conn.execute_batch(
        "CREATE TRIGGER fail_audit BEFORE INSERT ON audit_events BEGIN SELECT RAISE(FAIL, 'simulated audit failure'); END").unwrap();
    let result = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "correct", Some("Lyon"), Some("2026-02-01"), vec![slyon.clone()], vec![], "typo", "tester");
    assert!(result.is_err(), "audit failure must error: {result:?}");
    assert_eq!(counts(&store), before, "audit failure persists nothing");
    store.conn.execute_batch("DROP TRIGGER fail_audit").unwrap();

    // Failure on the edge insert rolls back fact + assertion + audit.
    store.conn.execute_batch(
        "CREATE TRIGGER fail_edge BEFORE INSERT ON fact_edges BEGIN SELECT RAISE(FAIL, 'simulated edge failure'); END").unwrap();
    let result = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "correct", Some("Lyon"), Some("2026-02-01"), vec![slyon.clone()], vec![], "typo", "tester");
    assert!(result.is_err(), "edge failure must error: {result:?}");
    assert_eq!(counts(&store), before, "edge failure persists nothing");
    store.conn.execute_batch("DROP TRIGGER fail_edge").unwrap();

    // Control: with no failing trigger the same correct succeeds.
    let receipt = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "correct", Some("Lyon"), Some("2026-02-01"), vec![slyon], vec![], "typo", "tester").unwrap();
    assert!(receipt.edge_id.is_some(), "control correct writes the edge");
    assert!(counts(&store).0 > before.0, "control persists the correction");
}


/// Regression 5: episode confirmation preserves occurrence identity —
/// omitted valid_from reinforces the original occurrence; a mismatched
/// explicit valid_from is rejected.
#[test]
fn episode_confirmation_preserves_occurrence_identity() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("epc1", "a", "alpha", "2026-01-01"), "Alice visited Paris.");
    let (pid, text) = passage(&store, "epc1");
    let s = support(&pid, &text, "Alice visited Paris");
    let mut ep = spec("kepc1", "Paris", "multi", "2026-01-05", vec![s.clone()]);
    ep.predicate = "visited".into();
    ep.fact_semantics = "episode".into();
    let fact_id = upsert_fact(&mut store, &ep).unwrap().fact_id;

    // Omitted valid_from: reinforces the same occurrence, same fact_id.
    let receipt = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "confirm", None, None, vec![s.clone()], vec![], "", "tester").unwrap();
    assert_eq!(receipt.fact_id.as_deref(), Some(fact_id.as_str()), "confirm merges same occurrence");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1, "no second visit created");

    // Mismatched explicit valid_from is rejected as invalid.
    let bad = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "confirm", None, Some("2026-01-07"), vec![s], vec![], "", "tester");
    assert!(matches!(bad, Err(StoreError::InvalidFact { .. })), "mismatched episode confirm rejected: {bad:?}");
}


/// Regression 6: scoped ranking feedback applies inside its scope (and in
/// explain) without bleeding into other scopes or unscoped reads; the bias
/// magnitude is exactly RANKING_BIAS_STEP.
#[test]
fn scoped_ranking_feedback_applies_in_scope_only() {
    let (_d, mut store) = test_store();
    let fact_id = write_grounded(&mut store, "sr1", "ksr1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    feedback::submit_ranking_feedback(&mut store, "alpha", "fact", &fact_id, "helpful", "prod", "tester").unwrap();

    let bias_in = |store: &Store, scope: &str| explain::explain_fact(store, &projects(), &explain::ExplainRequest {
        fact_id: Some(fact_id.clone()), subject: None, predicate: None,
        query: None, as_of: Some("2026-02-01".into()), scope: Some(scope.into()),
            include_metrics: false,
    }).unwrap().ranking_bias;

    assert_eq!(bias_in(&store, "prod"), Some(feedback::RANKING_BIAS_STEP), "scoped feedback applies in prod");
    assert_eq!(bias_in(&store, "PROD"), Some(feedback::RANKING_BIAS_STEP), "scope match is case-insensitive");
    assert_eq!(bias_in(&store, "staging"), None, "no bleed into staging");
    assert_eq!(bias_in(&store, ""), None, "no bleed into unscoped reads");

    // Unscoped feedback is global: visible in scoped and unscoped reads.
    feedback::submit_ranking_feedback(&mut store, "alpha", "fact", &fact_id, "helpful", "", "tester").unwrap();
    assert_eq!(bias_in(&store, ""), Some(feedback::RANKING_BIAS_STEP), "unscoped applies unscoped");
    assert_eq!(bias_in(&store, "prod"), Some(feedback::RANKING_BIAS_STEP * 2.0), "scoped and unscoped accumulate in scope");
    assert_eq!(bias_in(&store, "staging"), Some(feedback::RANKING_BIAS_STEP), "unscoped bleeds nowhere but applies everywhere");
}


/// Regression 8c: explain's stale-premise alerts carry the human display
/// name, never the raw ent-... id.
#[test]
fn explain_alerts_resolve_subject_display_names() {
    let (_d, mut store) = test_store();
    let premise = write_grounded(&mut store, "ea-p", "keap", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "ea-w", "keaw", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");
    let dependent = write_grounded(&mut store, "ea-d", "kead", "Carol", "plans", "visit", "multi", "2026-01-15", "2026-01-15");
    edge(&mut store, &dependent, &premise, "depends_on");
    let response = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(premise.clone()), subject: None, predicate: None,
        query: None, as_of: Some("2026-03-01".into()), scope: None,
            include_metrics: false,
    }).unwrap();
    assert_eq!(response.stale_premise_alerts.len(), 1, "one alert for the superseded premise: {:?}", response.stale_premise_alerts);
    assert_eq!(response.stale_premise_alerts[0].subject, "Alice", "display name not ent- id");
}


/// RFC3339 truth times are accepted in belief feedback exactly as in the
/// write path: an RFC3339-dated episode confirms with omitted valid_from
/// into the same occurrence.
#[test]
fn episode_confirmation_accepts_rfc3339_occurrence_dates() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rfc1", "a", "alpha", "2026-01-01"), "Alice visited Paris.");
    let (pid, text) = passage(&store, "rfc1");
    let s = support(&pid, &text, "Alice visited Paris");
    let mut ep = spec("krfc1", "Paris", "multi", "2026-01-05T10:00:00Z", vec![s.clone()]);
    ep.predicate = "visited".into();
    ep.fact_semantics = "episode".into();
    let fact_id = upsert_fact(&mut store, &ep).unwrap().fact_id;
    let receipt = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "confirm", None, None, vec![s], vec![], "", "tester").unwrap();
    assert_eq!(receipt.fact_id.as_deref(), Some(fact_id.as_str()), "RFC3339 episode confirm merges same occurrence");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1);
}

// ---------------------------------------------------------------------------
// N-round regressions
// ---------------------------------------------------------------------------


/// N2: confirming one of two same-name episodic facts resolved to distinct
/// object entities must target exactly that fact — never the same-name twin.
#[test]
fn confirm_targets_exact_fact_among_same_name_entity_twins() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("n2-r", "a", "alpha", "2026-01-05"), "User Paris trip.");
    let (pid, ptext) = passage(&store, "n2-r");
    let mut f1 = spec_full("n2-tx", "User", "visited", "Paris", "multi", "2026-01-05", vec![support(&pid, &ptext, "User Paris")]);
    f1.object_entity = Some("Paris, Texas".into());
    f1.fact_semantics = "episode".into();
    let mut f2 = spec_full("n2-fr", "User", "visited", "Paris", "multi", "2026-01-05", vec![support(&pid, &ptext, "User Paris")]);
    f2.object_entity = Some("Paris, France".into());
    f2.fact_semantics = "episode".into();
    let texas = upsert_fact(&mut store, &f1).unwrap().fact_id;
    let france = upsert_fact(&mut store, &f2).unwrap().fact_id;
    assert_ne!(texas, france, "distinct entity resolution, distinct facts");

    let assertion_count = |store: &Store, fact_id: &str| -> i64 {
        store.conn.query_row("SELECT COUNT(*) FROM fact_assertions WHERE fact_id = ?1", [fact_id], |r| r.get(0)).unwrap()
    };
    assert_eq!(assertion_count(&store, &texas), 1);
    assert_eq!(assertion_count(&store, &france), 1);

    let receipt = feedback::submit_belief_feedback(
        &mut store, "alpha", &france, "confirm", None, None,
        vec![support(&pid, &ptext, "User Paris")], vec![], "trip confirmed", "tester",
    ).unwrap();
    assert_eq!(receipt.fact_id.as_deref(), Some(france.as_str()), "confirm hits the exact target");
    assert_eq!(assertion_count(&store, &france), 2, "target gained the confirming assertion");
    assert_eq!(assertion_count(&store, &texas), 1, "same-name twin untouched");

    // Object entity identity preserved through the confirmation merge.
    let entity: Option<String> = store.conn.query_row(
        "SELECT object_entity_id FROM facts WHERE fact_id = ?1", [&france], |r| r.get(0)).unwrap();
    let france_entity: Option<String> = store.conn.query_row(
        "SELECT object_entity_id FROM facts WHERE fact_id = ?1", [&texas], |r| r.get(0)).unwrap();
    assert_ne!(entity, france_entity, "entity identities stay distinct");
    assert!(entity.is_some(), "resolved object entity identity preserved");
}


/// Regression: the fact_biases aggregate query binds correctly for both
/// single- and multi-project callers. Before the fix, mixed anonymous and
/// numbered placeholders aliased the project filter onto the scope parameter
/// for one project and exceeded the bound-parameter count for two or more —
/// silently empty biases in the first case, a hard SQLite error in the
/// second.
#[test]
fn fact_biases_binds_correctly_for_single_and_multi_project_callers() {
    let (_d, mut store) = test_store();
    let fact_id = write_grounded(&mut store, "fb1", "kfb1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    feedback::submit_ranking_feedback(&mut store, "alpha", "fact", &fact_id, "helpful", "", "tester").unwrap();
    let single = feedback::fact_biases(&store, &["alpha".to_string()], "").unwrap();
    assert_eq!(single.get(&fact_id), Some(&feedback::RANKING_BIAS_STEP), "single-project bias loads");
    let multi = feedback::fact_biases(&store, &["alpha".to_string(), "beta".to_string()], "").unwrap();
    assert_eq!(multi.get(&fact_id), Some(&feedback::RANKING_BIAS_STEP), "multi-project bias loads without parameter error");
    let scoped = feedback::fact_biases(&store, &["alpha".to_string()], "prod").unwrap();
    assert_eq!(scoped.get(&fact_id), Some(&feedback::RANKING_BIAS_STEP), "unscoped feedback visible in scoped reads");
    let foreign = feedback::fact_biases(&store, &["beta".to_string()], "").unwrap();
    assert!(!foreign.contains_key(&fact_id), "no cross-project bleed");
}

// ---------- Conflicted-premise policy invariant tests ----------
