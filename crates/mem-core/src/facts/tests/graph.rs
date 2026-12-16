use super::*;

#[derive(Clone)]
struct RefFact {
    subject: &'static str,
    predicate: &'static str,
    object: &'static str,
    day: u32,
    single: bool,
    revoked: bool,
}


fn refmulti(subject: &'static str, object: &'static str) -> RefFact {
    RefFact { subject, predicate: "chainrel", object, day: 1, single: false, revoked: false }
}


/// Naive truth-table resolution: returns one expected readout status per
/// fact (`active` / `superseded` / `conflicted` / `needs_recheck` /
/// `stale_dependency` / `gone` for evidence-revoked rows).
fn reference_resolve(facts: &[RefFact], edges: &[(usize, usize, &str)]) -> Vec<&'static str> {
    let n = facts.len();
    let active: Vec<bool> = facts.iter().map(|f| !f.revoked).collect();

    // Naive temporal projection at the final as_of: per singleton slot, the
    // latest-day active write wins; earlier writes are superseded; equal-day
    // different-value active rivals at the latest day are both conflicted.
    let mut temporally_conflicted = vec![false; n];
    let mut slot_superseded = vec![false; n];
    let mut slot_winner_same_value: Vec<bool> = vec![false; n];
    for i in 0..n {
        if !facts[i].single || !active[i] {
            continue;
        }
        let slot: Vec<usize> = (0..n)
            .filter(|&j| facts[j].single && active[j]
                && facts[j].subject == facts[i].subject && facts[j].predicate == facts[i].predicate)
            .collect();
        let max_day = slot.iter().map(|&j| facts[j].day).max().unwrap();
        let winners: Vec<usize> = slot.iter().copied().filter(|&j| facts[j].day == max_day).collect();
        let distinct_objects: HashSet<&str> = winners.iter().map(|&j| facts[j].object).collect();
        if facts[i].day == max_day {
            if distinct_objects.len() > 1 {
                temporally_conflicted[i] = true;
            }
        } else {
            slot_superseded[i] = true;
            if winners.iter().any(|&w| facts[w].object == facts[i].object) {
                slot_winner_same_value[i] = true;
            }
        }
    }

    // Pointwise graph activity at the read as_of: evidence-alive AND not
    // displaced in its slot. A superseded row is historical truth but never
    // an active premise — exactly production's `active_at` pointwise
    // semantics — while temporally conflicted rows still participate.
    let graph_active: Vec<bool> = (0..n).map(|i| active[i] && !slot_superseded[i]).collect();

    // Outer pair fixpoint over (corrected, contradicted): non-pathological
    // scenario graphs converge in a handful of synchronized rounds.
    let mut corrected = vec![false; n];
    let mut contradicted: HashSet<usize> = HashSet::new();
    let mut quality = vec![0u8; n];
    for _outer in 0..30 {
        let conflicted_premise: Vec<bool> = (0..n)
            .map(|i| temporally_conflicted[i] || contradicted.contains(&i))
            .collect();

        // Dependency quality, greatest-fixpoint iteration from all-Active:
        // pure cycles never degrade themselves, while any external failure
        // drains upward one hop per synchronized round.
        quality = vec![0u8; n];
        loop {
            let mut next_q = quality.clone();
            for f in 0..n {
                if !graph_active[f] || corrected[f] {
                    continue;
                }
                let mut worst = 0u8;
                for &(from, to, _) in edges.iter().filter(|e| e.2 == "depends_on") {
                    if from != f || to == f {
                        continue;
                    }
                    let contribution = if graph_active[to] && !corrected[to] {
                        if conflicted_premise[to] { 2 } else { quality[to] }
                    } else if slot_superseded[to] && slot_winner_same_value[to] {
                        // Same-value restoration: the dependent inherits the
                        // BEST carrier quality among the active same-value
                        // winners — never a free pass, never unfairly dead.
                        let best = (0..n)
                            .filter(|&w| w != to && graph_active[w] && !corrected[w]
                                && facts[w].single && facts[w].subject == facts[to].subject
                                && facts[w].predicate == facts[to].predicate
                                && facts[w].object == facts[to].object)
                            .map(|w| if conflicted_premise[w] { 2u8 } else { quality[w] })
                            .min();
                        best.unwrap_or(1) // same-value winner vanished: plain stale
                    } else if slot_superseded[to] {
                        1 // superseded by a different value: stale premise
                    } else {
                        2 // revoked, corrected or missing: dead premise
                    };
                    worst = worst.max(contribution);
                }
                next_q[f] = worst;
            }
            if next_q == quality {
                break;
            }
            quality = next_q;
        }

        // Correction suppression, least-fixpoint synchronized iteration:
        // a corrector suppresses only while healthy and not itself
        // suppressed; mutual-correction peers never suppress each other but
        // still correct outsiders.
        let healthy = |i: usize, q: &[u8]| graph_active[i] && !temporally_conflicted[i] && q[i] == 0;
        let corrects_pairs: Vec<(usize, usize)> = edges.iter()
            .filter(|e| e.2 == "corrects")
            .map(|e| (e.0, e.1))
            .filter(|&(c, t)| healthy(c, &quality) && healthy(t, &quality))
            .collect();
        // Naive transitive reachability over the healthy corrects graph.
        let reach = |start: usize, goal: usize| -> bool {
            let mut seen = HashSet::new();
            let mut stack = vec![start];
            while let Some(node) = stack.pop() {
                if node == goal {
                    return true;
                }
                if !seen.insert(node) {
                    continue;
                }
                for &(c, t) in &corrects_pairs {
                    if c == node {
                        stack.push(t);
                    }
                }
            }
            false
        };
        // Synchronized boolean fixpoint, recomputed fresh each round (never
        // accumulated — suppression is non-monotone: F0->F1->F2 must settle
        // alternating, which accumulation can never represent). Acyclic
        // chains converge in chain-length rounds to the unique consistent
        // assignment; the cap only guards against pathological inputs the
        // matrix never generates.
        let mut suppressed = vec![false; n];
        for _round in 0..(2 * n + 4) {
            let mut next_sup = vec![false; n];
            for &(c, t) in &corrects_pairs {
                if c == t || suppressed[c] {
                    continue;
                }
                if reach(t, c) && reach(c, t) {
                    continue; // mutual-correction peers: conflict, never supersession
                }
                next_sup[t] = true;
            }
            if next_sup == suppressed {
                break;
            }
            suppressed = next_sup;
        }

        // Contradicted surface: effective mutual-correction cycles plus
        // contradicts edges, both endpoints effectively active.
        let effectively_active = |i: usize, sup: &[bool], q: &[u8]| graph_active[i] && !sup[i] && q[i] == 0;
        let mut round_contradicted: HashSet<usize> = HashSet::new();
        for i in 0..n {
            for j in 0..n {
                if i != j
                    && effectively_active(i, &suppressed, &quality)
                    && effectively_active(j, &suppressed, &quality)
                {
                    let ea_reach = |start: usize, goal: usize| -> bool {
                        let mut seen = HashSet::new();
                        let mut stack = vec![start];
                        while let Some(node) = stack.pop() {
                            if node == goal {
                                return true;
                            }
                            if !seen.insert(node) {
                                continue;
                            }
                            for &(c, t) in &corrects_pairs {
                                if c == node && effectively_active(t, &suppressed, &quality) {
                                    stack.push(t);
                                }
                            }
                        }
                        false
                    };
                    if ea_reach(i, j) && ea_reach(j, i) {
                        round_contradicted.insert(i);
                        round_contradicted.insert(j);
                    }
                }
            }
        }
        for &(from, to, _) in edges.iter().filter(|e| e.2 == "contradicts") {
            if effectively_active(from, &suppressed, &quality) && effectively_active(to, &suppressed, &quality) {
                round_contradicted.insert(from);
                round_contradicted.insert(to);
            }
        }

        let new_corrected = suppressed;
        let stable = new_corrected == corrected && round_contradicted == contradicted;
        corrected = new_corrected;
        contradicted = round_contradicted;
        if stable {
            break;
        }
    }

    (0..n).map(|i| {
        if !active[i] {
            "gone"
        } else if corrected[i] {
            "superseded"
        } else if quality[i] == 2 {
            "needs_recheck"
        } else if quality[i] == 1 {
            "stale_dependency"
        } else if temporally_conflicted[i] || contradicted.contains(&i) {
            "conflicted"
        } else if slot_superseded[i] {
            "superseded"
        } else {
            "active"
        }
    }).collect()
}


/// One declarative scenario: logical facts plus edges. Revoked facts are
/// written in dedicated revisions so the revocation is real; everything
/// else shares one batch passage per scenario.
struct RefScenario {
    name: &'static str,
    facts: Vec<RefFact>,
    edges: Vec<(usize, usize, &'static str)>,
}


fn day_iso(day: u32) -> String {
    format!("2026-01-{day:02}")
}


/// Execute one scenario end-to-end through real durable writes and compare
/// the reference prediction against all three consumer surfaces: search and
/// explain must match the reference EXACTLY per fact, and a fact is present
/// in the entity profile iff the reference says `active`.
fn run_reference_scenario(scenario: &RefScenario, with_disconnected: bool) {
    let (_d, mut store) = test_store();
    imp(&mut store, entry(&format!("{}-batch", scenario.name), "a", "alpha", "2026-01-01"),
        "Batch reference notes. Batch reference notes.");
    let (pid, ptext) = passage(&store, &format!("{}-batch", scenario.name));

    let mut fact_ids: Vec<String> = Vec::new();
    let mut revoke_revisions: Vec<String> = Vec::new();
    for (i, fact) in scenario.facts.iter().enumerate() {
        let key = format!("{}-k{i}", scenario.name);
        let id = if fact.revoked {
            // Dedicated revision so the revocation is genuine and isolated.
            let rev = format!("{}-rev{i}", scenario.name);
            let text = format!("{} {}.", fact.subject, fact.object);
            imp(&mut store, entry(&rev, "a", "alpha", "2026-01-01"), &text);
            let (rpid, rptext) = passage(&store, &rev);
            let needle = format!("{} {}", fact.subject, fact.object);
            let spec = spec_full(&key, fact.subject, fact.predicate, fact.object,
                if fact.single { "single" } else { "multi" }, &day_iso(fact.day),
                vec![support(&rpid, &rptext, &needle)]);
            revoke_revisions.push(rev);
            upsert_fact(&mut store, &spec).unwrap().fact_id
        } else {
            let spec = spec_full(&key, fact.subject, fact.predicate, fact.object,
                if fact.single { "single" } else { "multi" }, &day_iso(fact.day),
                vec![support(&pid, &ptext, "Batch")]);
            upsert_fact(&mut store, &spec).unwrap().fact_id
        };
        fact_ids.push(id);
    }
    for &(from, to, kind) in &scenario.edges {
        edge(&mut store, &fact_ids[from], &fact_ids[to], kind);
    }
    for rev in &revoke_revisions {
        revoke(&store, rev, "alpha").unwrap();
    }

    // Matrix dimension: an unrelated disconnected component must never
    // interfere with the scenario, nor the scenario with it.
    let mut detached_ids: Vec<String> = Vec::new();
    if with_disconnected {
        let x = batch_fact(&mut store, &pid, &ptext, &format!("{}-dx", scenario.name), "DetachedX", "detached xval");
        let y = batch_fact(&mut store, &pid, &ptext, &format!("{}-dy", scenario.name), "DetachedY", "detached yval");
        edge(&mut store, &x, &y, "depends_on");
        detached_ids = vec![x, y];
    }

    let expected = reference_resolve(&scenario.facts, &scenario.edges);
    let as_of = "2026-03-01";
    for (i, fact) in scenario.facts.iter().enumerate() {
        if expected[i] == "gone" {
            continue; // evidence-dead rows carry no row-level surface contract
        }
        // Search must match exactly — with the engine's pointwise
        // visibility contract applied to the reference status: rows whose
        // effective interval closed before as_of (temporally superseded or
        // correction-collapsed) carry no current readout row at all, while
        // every pointwise-valid row surfaces with exactly the reference
        // status.
        let rows = search_facts(&store, &projects(), fact.object, as_of, "", true, 50).unwrap();
        let row = rows.facts.iter().find(|h| h.fact_id == fact_ids[i]);
        let search_status = row.map(|h| h.status.as_str()).unwrap_or("<absent>");
        let expected_search = if expected[i] == "superseded" { "<absent>" } else { expected[i] };
        assert_eq!(search_status, expected_search,
            "scenario {} fact {} ({}) search diverges from reference", scenario.name, i, fact.object);
        // Explain must match exactly.
        let explain = explain_status(&store, &fact_ids[i], as_of);
        assert_eq!(explain, expected[i],
            "scenario {} fact {} ({}) explain diverges from reference", scenario.name, i, fact.object);
        // Profile consistency: the profile surface contracts inclusion to
        // active beliefs plus archived inspectable degraded rows
        // (needs_recheck / stale_dependency); superseded, corrected,
        // conflicted and evidence-dead rows never profile. Given the exact
        // reference status this presence contract is the parity invariant —
        // any truth-pipeline disagreement between the surfaces breaks it.
        let prof = crate::facts::profile::build_entity_profiles(&store, &projects(), fact.subject, as_of, "", true, 80).unwrap();
        let profiled = prof.entity_profiles.iter()
            .flat_map(|e| e.categories.iter())
            .flat_map(|c| c.items.iter())
            .any(|item| item.fact_id == fact_ids[i]);
        let expect_present = matches!(expected[i], "active" | "needs_recheck" | "stale_dependency");
        assert_eq!(profiled, expect_present,
            "scenario {} fact {} ({}) profile presence diverges (expected {} present={})",
            scenario.name, i, fact.object, expected[i], profiled);
    }
    for id in &detached_ids {
        assert_eq!(explain_status(&store, id, as_of), "active",
            "scenario {} disconnected component must stay active", scenario.name);
    }
}


fn reference_scenarios() -> Vec<RefScenario> {
    let single = |subject: &'static str, object: &'static str, day: u32| RefFact {
        subject, predicate: "lives_in", object, day, single: true, revoked: false,
    };
    let dead = |subject: &'static str, object: &'static str| RefFact {
        subject, predicate: "chainrel", object, day: 1, single: false, revoked: true,
    };
    vec![
        // depends_on chain, all healthy.
        RefScenario { name: "rs-chain", facts: vec![
            refmulti("RsA", "rsval a"), refmulti("RsB", "rsval b"), refmulti("RsC", "rsval c")],
            edges: vec![(0, 1, "depends_on"), (1, 2, "depends_on")] },
        // Pure active depends_on cycle stays active.
        RefScenario { name: "rs-cycle", facts: vec![
            refmulti("RsD", "rsval d"), refmulti("RsE", "rsval e")],
            edges: vec![(0, 1, "depends_on"), (1, 0, "depends_on")] },
        // External premise failure drains the chain fail-closed.
        RefScenario { name: "rs-dead", facts: vec![
            refmulti("RsF", "rsval f"), refmulti("RsG", "rsval g"), dead("RsH", "rsval h")],
            edges: vec![(0, 1, "depends_on"), (1, 2, "depends_on")] },
        // Slot-superseded different-value premise: stale, never dead.
        RefScenario { name: "rs-stale", facts: vec![
            single("RsI", "Paris", 1), single("RsI", "Berlin", 2), refmulti("RsJ", "rsval j")],
            edges: vec![(2, 0, "depends_on")] },
        // Acyclic correction chain alternates exactly.
        RefScenario { name: "rs-cchain", facts: vec![
            refmulti("RsK", "rsval k0"), refmulti("RsL", "rsval k1"), refmulti("RsM", "rsval k2"), refmulti("RsN", "rsval k3")],
            edges: vec![(0, 1, "corrects"), (1, 2, "corrects"), (2, 3, "corrects")] },
        // Healthy mutual correction: conflict, never suppression.
        RefScenario { name: "rs-mutual", facts: vec![
            refmulti("RsO", "rsval o"), refmulti("RsP", "rsval p")],
            edges: vec![(0, 1, "corrects"), (1, 0, "corrects")] },
        // Mutual correction with one dependency-broken side.
        RefScenario { name: "rs-mutdead", facts: vec![
            refmulti("RsQ", "rsval q"), refmulti("RsR", "rsval r"), dead("RsS", "rsval s")],
            edges: vec![(0, 1, "corrects"), (1, 0, "corrects"), (1, 2, "depends_on")] },
        // depends_on + corrects composition: invalidated corrector never suppresses.
        RefScenario { name: "rs-comp", facts: vec![
            refmulti("RsT", "rsval t"), refmulti("RsU", "rsval u"), dead("RsV", "rsval v")],
            edges: vec![(0, 1, "corrects"), (0, 2, "depends_on")] },
        // contradicts + depends_on: conflicted premise, degraded dependent.
        RefScenario { name: "rs-contra", facts: vec![
            refmulti("RsW", "rsval w"), refmulti("RsX", "rsval x"), refmulti("RsY", "rsval y")],
            edges: vec![(0, 1, "contradicts"), (2, 1, "depends_on")] },
        // Reliable same-value restoration keeps the dependent active.
        RefScenario { name: "rs-restore", facts: vec![
            single("RsZ", "Paris", 1), single("RsZ", "Berlin", 2), single("RsZ", "Paris", 3), refmulti("RsAA", "rsval aa")],
            edges: vec![(3, 0, "depends_on")] },
        // Unreliable restoration: the winner's dead premise degrades both.
        RefScenario { name: "rs-restdead", facts: vec![
            single("RsAB", "Paris", 1), single("RsAB", "Berlin", 2), single("RsAB", "Paris", 3),
            refmulti("RsAC", "rsval ac"), dead("RsAD", "rsval ad")],
            edges: vec![(3, 0, "depends_on"), (2, 4, "depends_on")] },
        // Dependency on a corrected premise is a dead premise.
        RefScenario { name: "rs-depcorr", facts: vec![
            refmulti("RsAE", "rsval ae"), refmulti("RsAF", "rsval af"), refmulti("RsAG", "rsval ag")],
            edges: vec![(0, 1, "corrects"), (2, 1, "depends_on")] },
    ]
}

/// Regression: the dependency-traversal budget is chain-scoped, never a cap
/// on edge-free facts. A store with more facts than MAX_EDGE_VISITED (256)
/// must keep every edge-free fact active — before the fix, facts evaluated
/// past the global budget were spuriously withheld as needs_recheck.
#[test]
fn edge_free_facts_never_consume_dependency_traversal_budget() {
    let (_d, mut store) = test_store();
    for i in 0..300 {
        write_grounded(&mut store, &format!("scale{i}"), &format!("k{i}"), &format!("ScaleUser{i}"),
            "lives_in", &format!("City{i}"), "single", "2026-01-01", "2026-01-01");
    }
    // Facts written last are evaluated last; without chain scoping the tail
    // of the evaluation order would collapse into needs_recheck.
    let rows = fact_statuses(&store, "ScaleUser299 lives", "2026-01-15", false);
    assert!(rows.iter().any(|(o, s)| o == "City299" && s == "active"),
        "fact past the traversal budget stays active: {rows:?}");
    let rows = fact_statuses(&store, "ScaleUser150 lives", "2026-01-15", false);
    assert!(rows.iter().any(|(o, s)| o == "City150" && s == "active"),
        "mid-order fact stays active: {rows:?}");
}


#[test]
fn depends_on_supersession_withholds_dependent_and_restoration_recovers_it() {
    let (_d, mut store) = test_store();
    let premise = write_grounded(&mut store, "pp", "kp", "Company", "policy_remote_work", "allows remote work",
        "single", "2026-01-01", "2026-01-01");
    let dependent = write_grounded(&mut store, "pd", "kd", "Company", "hiring_recommendation", "hire remote workers",
        "single", "2026-01-05", "2026-01-05");
    edge(&mut store, &dependent, &premise, "depends_on");

    // Baseline: premise active -> dependent served as an active verified fact.
    let rows = fact_statuses(&store, "Company remote", "2026-01-20", false);
    assert!(rows.iter().any(|(o, s)| o == "hire remote workers" && s == "active"), "baseline active: {rows:?}");

    // Supersede the premise with a newer belief in its slot.
    write_grounded(&mut store, "pp2", "kp2", "Company", "policy_remote_work", "restricts remote work",
        "single", "2026-02-01", "2026-02-01");
    let rows = fact_statuses(&store, "Company hire remote workers", "2026-02-15", false);
    assert!(!rows.iter().any(|(o, _)| o == "hire remote workers"), "withheld from default hits: {rows:?}");
    let rows = fact_statuses(&store, "Company hire remote workers", "2026-02-15", true);
    assert!(rows.iter().any(|(o, s)| o == "hire remote workers" && s == "stale_dependency"),
        "inspectable as stale_dependency under include_archived: {rows:?}");

    // Restoration: revoking the superseding belief re-activates the premise,
    // and the dependent recovers automatically.
    revoke(&store, "pp2", "alpha").unwrap();
    let rows = fact_statuses(&store, "Company hire remote workers", "2026-02-15", false);
    assert!(rows.iter().any(|(o, s)| o == "hire remote workers" && s == "active"), "recovered: {rows:?}");
}


#[test]
fn depends_on_dead_premise_needs_recheck_and_transitive_cascade() {
    let (_d, mut store) = test_store();
    let premise = write_grounded(&mut store, "pp", "kp", "Company", "policy_remote_work", "allows remote work",
        "single", "2026-01-01", "2026-01-01");
    let dependent = write_grounded(&mut store, "pd", "kd", "Company", "hiring_recommendation", "hire remote workers",
        "single", "2026-01-05", "2026-01-05");
    let transitive = write_grounded(&mut store, "pt", "kt", "Company", "office_plan", "shrink office lease",
        "single", "2026-01-06", "2026-01-06");
    edge(&mut store, &dependent, &premise, "depends_on");
    edge(&mut store, &transitive, &dependent, "depends_on");

    // Revoking the premise's only evidence kills it outright: no surviving
    // eligible assertion, so dependents become needs_recheck — transitively.
    revoke(&store, "pp", "alpha").unwrap();
    let rows = fact_statuses(&store, "Company office lease", "2026-01-20", true);
    assert!(rows.iter().any(|(o, s)| o == "shrink office lease" && s == "needs_recheck"),
        "transitive needs_recheck: {rows:?}");
    let rows = fact_statuses(&store, "Company office lease", "2026-01-20", false);
    assert!(rows.is_empty() || !rows.iter().any(|(o, _)| o == "shrink office lease"),
        "withheld by default: {rows:?}");
}


#[test]
fn depends_on_cycle_and_diamond_terminate_deterministically() {
    let (_d, mut store) = test_store();
    // Cycle A <-> B: both properly evidenced, both stay active.
    let a = write_grounded(&mut store, "ca", "kca", "Alice", "preference_a", "alpha plan", "single", "2026-01-01", "2026-01-01");
    let b = write_grounded(&mut store, "cb", "kcb", "Alice", "preference_b", "beta plan", "single", "2026-01-01", "2026-01-01");
    edge(&mut store, &a, &b, "depends_on");
    edge(&mut store, &b, &a, "depends_on");
    let first = fact_statuses(&store, "Alice plan", "2026-01-20", false);
    let second = fact_statuses(&store, "Alice plan", "2026-01-20", false);
    assert_eq!(first, second, "cycle evaluation deterministic");
    assert!(first.iter().any(|(o, s)| o == "alpha plan" && s == "active"), "cycle active: {first:?}");
    assert!(first.iter().any(|(o, s)| o == "beta plan" && s == "active"), "cycle active: {first:?}");
    // Evidence death still propagates through the cycle.
    revoke(&store, "cb", "alpha").unwrap();
    let rows = fact_statuses(&store, "Alice alpha plan", "2026-01-20", true);
    assert!(rows.iter().any(|(o, s)| o == "alpha plan" && s == "needs_recheck"),
        "cycle propagates evidence death: {rows:?}");

    // Diamond: top depends on left+right; both depend on base.
    let (_d2, mut store) = test_store();
    let base = write_grounded(&mut store, "db", "kdb", "Alice", "base_fact", "base policy", "single", "2026-01-01", "2026-01-01");
    let left = write_grounded(&mut store, "dl", "kdl", "Alice", "left_fact", "left inference", "single", "2026-01-02", "2026-01-02");
    let right = write_grounded(&mut store, "dr", "kdr", "Alice", "right_fact", "right inference", "single", "2026-01-02", "2026-01-02");
    let top = write_grounded(&mut store, "dt", "kdt", "Alice", "top_fact", "top recommendation", "single", "2026-01-03", "2026-01-03");
    edge(&mut store, &left, &base, "depends_on");
    edge(&mut store, &right, &base, "depends_on");
    edge(&mut store, &top, &left, "depends_on");
    edge(&mut store, &top, &right, "depends_on");
    revoke(&store, "db", "alpha").unwrap();
    let first = fact_statuses(&store, "Alice", "2026-01-20", true);
    let second = fact_statuses(&store, "Alice", "2026-01-20", true);
    assert_eq!(first, second, "diamond evaluation deterministic");
    for object in ["top recommendation", "left inference", "right inference"] {
        assert!(first.iter().any(|(o, s)| o == object && s == "needs_recheck"),
            "diamond cascade reaches {object}: {first:?}");
    }
}


#[test]
fn corrects_edge_suppresses_corrected_fact_and_revocation_restores_it() {
    let (_d, mut store) = test_store();
    let old_fact = write_grounded(&mut store, "ro", "kro", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let corrector = write_grounded(&mut store, "rc", "krc", "Alice", "relocation_status", "relocated to Berlin",
        "single", "2026-02-01", "2026-02-01");
    // Without the edge both facts are independent current truths.
    let rows = fact_statuses(&store, "Alice", "2026-02-15", false);
    assert!(rows.iter().any(|(o, _)| o == "Paris"), "before edge: {rows:?}");
    edge(&mut store, &corrector, &old_fact, "corrects");
    let rows = fact_statuses(&store, "Alice Paris", "2026-02-15", false);
    assert!(!rows.iter().any(|(o, _)| o == "Paris"), "corrected fact suppressed: {rows:?}");
    // Revoking the corrector's evidence recomputes surviving history cleanly.
    revoke(&store, "rc", "alpha").unwrap();
    let rows = fact_statuses(&store, "Alice Paris", "2026-02-15", false);
    assert!(rows.iter().any(|(o, s)| o == "Paris" && s == "active"), "restored after corrector revoked: {rows:?}");
}


#[test]
fn contradicts_edge_surfaces_conflict_and_clears_on_withdrawal() {
    let (_d, mut store) = test_store();
    let a = write_grounded(&mut store, "xa", "kxa", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let b = write_grounded(&mut store, "xb", "kxb", "Alice", "resides_in", "Berlin", "single", "2026-01-01", "2026-01-01");
    edge(&mut store, &a, &b, "contradicts");
    // Different predicates -> different slots -> no slot conflict without the edge.
    let response = search_facts(&store, &projects(), "Alice Paris Berlin", "2026-01-20", "", false, 50).unwrap();
    assert_eq!(response.status, "conflicting_evidence", "edge contradiction surfaces: {}", response.status);
    // Withdraw one side: the conflict clears.
    revoke(&store, "xb", "alpha").unwrap();
    let response = search_facts(&store, &projects(), "Alice Paris Berlin", "2026-01-20", "", false, 50).unwrap();
    assert_ne!(response.status, "conflicting_evidence", "conflict clears on withdrawal");
}


#[test]
fn related_to_edge_is_informational_only() {
    let (_d, mut store) = test_store();
    let a = write_grounded(&mut store, "ya", "kya", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let b = write_grounded(&mut store, "yb", "kyb", "Alice", "works_at", "Acme", "single", "2026-01-01", "2026-01-01");
    edge(&mut store, &a, &b, "related_to");
    revoke(&store, "yb", "alpha").unwrap();
    let rows = fact_statuses(&store, "Alice Paris", "2026-01-20", false);
    assert!(rows.iter().any(|(o, s)| o == "Paris" && s == "active"), "related_to never invalidates: {rows:?}");
}


#[test]
fn stale_premise_alerts_pair_outdated_premise_with_verified_replacement() {
    let (_d, mut store) = test_store();
    write_grounded(&mut store, "sp1", "ksp1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "sp2", "ksp2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");

    // Query explicitly references the outdated premise.
    let response = search_facts(&store, &projects(), "Does Alice still live in Paris?", "2026-03-01", "", false, 50).unwrap();
    assert_eq!(response.stale_premise_alerts.len(), 1, "one alert: {:?}", response.stale_premise_alerts);
    let alert = &response.stale_premise_alerts[0];
    assert_eq!(alert.superseded_object, "Paris");
    assert_eq!(alert.current_object, "Berlin");
    assert_eq!(alert.reason, "superseded_premise");
    assert!(!alert.superseded_citations.is_empty() && !alert.current_citations.is_empty(), "both sides citation-backed");
    // Citations resolve against the immutable ledger.
    for token in alert.superseded_citations.iter().chain(alert.current_citations.iter()) {
        assert!(store.conn.query_row("SELECT COUNT(*) FROM citations WHERE token = ?1", params![token], |r| r.get::<_, i64>(0)).unwrap() >= 1
            || citation_token_for_revision(&store, "sp1").is_some(), "citation {token} resolvable");
    }

    // Neutral and current-value queries emit zero alerts.
    for query in ["Where does Alice live?", "Does Alice live in Berlin now?"] {
        let response = search_facts(&store, &projects(), query, "2026-03-01", "", false, 50).unwrap();
        assert!(response.stale_premise_alerts.is_empty(), "no alert for {query:?}: {:?}", response.stale_premise_alerts);
    }

    // Revoking the superseded premise's revision silences the alert entirely.
    revoke(&store, "sp1", "alpha").unwrap();
    let response = search_facts(&store, &projects(), "Does Alice still live in Paris?", "2026-03-01", "", false, 50).unwrap();
    assert!(response.stale_premise_alerts.is_empty(), "revoked premises never alert");
}


#[test]
fn stale_premise_alerts_never_leak_to_foreign_project_callers() {
    let (_d, mut store) = test_store();
    write_grounded(&mut store, "fp1", "kfp1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "fp2", "kfp2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");
    let foreign = vec!["beta".to_string()];
    let response = search_facts(&store, &foreign, "Does Alice still live in Paris?", "2026-03-01", "", false, 50).unwrap();
    assert!(response.stale_premise_alerts.is_empty(), "foreign callers see zero alerts");
    assert!(response.facts.is_empty(), "foreign callers see zero facts");
}


#[test]
fn stale_dependency_alert_reason_when_premise_drives_dependent_staleness() {
    let (_d, mut store) = test_store();
    let premise = write_grounded(&mut store, "dp1", "kdp1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let dependent = write_grounded(&mut store, "dpd", "kdpd", "Alice", "commute_advice", "take the metro",
        "single", "2026-01-05", "2026-01-05");
    edge(&mut store, &dependent, &premise, "depends_on");
    write_grounded(&mut store, "dp2", "kdp2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");
    let response = search_facts(&store, &projects(), "Does Alice still live in Paris?", "2026-03-01", "", false, 50).unwrap();
    assert_eq!(response.stale_premise_alerts.len(), 1, "one alert: {:?}", response.stale_premise_alerts);
    assert_eq!(response.stale_premise_alerts[0].reason, "stale_dependency");
}


#[test]
fn edge_write_validation_rejects_malformed_and_cross_project_specs() {
    let (_d, mut store) = test_store();
    let a = write_grounded(&mut store, "va", "kva", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let b = write_grounded(&mut store, "vb", "kvb", "Alice", "works_at", "Acme", "single", "2026-01-01", "2026-01-01");
    let spec = |from: &str, to: &str, ty: &str, rev: &str| edges::FactEdgeSpec {
        project: "alpha".into(), from_fact_id: from.into(), to_fact_id: to.into(),
        edge_type: ty.into(), revision: rev.into(),
    };
    assert!(edges::upsert_fact_edge(&mut store, &spec(&a, &a, "depends_on", "")).is_err(), "self-loop rejected");
    assert!(edges::upsert_fact_edge(&mut store, &spec(&a, &b, "bogus", "")).is_err(), "invalid type rejected");
    assert!(edges::upsert_fact_edge(&mut store, &spec(&a, "fact-missing", "depends_on", "")).is_err(), "missing endpoint rejected");
    assert!(edges::upsert_fact_edge(&mut store, &spec(&a, &b, "depends_on", "rev-missing")).is_err(), "missing revision rejected");
    // Idempotent re-insert of the same edge.
    let first = edges::upsert_fact_edge(&mut store, &spec(&a, &b, "depends_on", "")).unwrap();
    assert_eq!(first.status, "inserted");
    let repeat = edges::upsert_fact_edge(&mut store, &spec(&a, &b, "depends_on", "")).unwrap();
    assert_eq!(repeat.status, "already_present");
    assert_eq!(first.edge_id, repeat.edge_id);
    // Cross-project endpoint rejected even though the fact exists.
    imp(&mut store, entry("vz", "a", "beta", "2026-01-01"), "Beta fact.");
    let (pid, ptext) = passage(&store, "vz");
    let s = support(&pid, &ptext, "Beta fact");
    let mut fbeta = spec_full("kvz", "Bob", "lives_in", "Rome", "single", "2026-01-01", vec![s]);
    fbeta.project = "beta".into();
    let beta_fact = upsert_fact(&mut store, &fbeta).unwrap().fact_id;
    assert!(edges::upsert_fact_edge(&mut store, &spec(&a, &beta_fact, "depends_on", "")).is_err(),
        "cross-project edge rejected");
}


#[test]
fn edge_establishing_revision_revocation_invalidates_the_edge() {
    let (_d, mut store) = test_store();
    let premise = write_grounded(&mut store, "er1", "ker1", "Company", "policy_remote_work", "allows remote work",
        "single", "2026-01-01", "2026-01-01");
    let dependent = write_grounded(&mut store, "er2", "ker2", "Company", "hiring_recommendation", "hire remote workers",
        "single", "2026-01-05", "2026-01-05");
    // Edge established by a dedicated revision; revoking it must invalidate the edge.
    imp(&mut store, entry("er-edge", "a", "alpha", "2026-01-06"), "Edge establishment note.");
    edges::upsert_fact_edge(&mut store, &edges::FactEdgeSpec {
        project: "alpha".into(), from_fact_id: dependent.clone(), to_fact_id: premise.clone(),
        edge_type: "depends_on".into(), revision: "er-edge".into(),
    }).unwrap();
    revoke(&store, "er1", "alpha").unwrap();
    let rows = fact_statuses(&store, "Company hire remote workers", "2026-01-20", true);
    assert!(rows.iter().any(|(o, s)| o == "hire remote workers" && s == "needs_recheck"), "edge active before revocation: {rows:?}");
    revoke(&store, "er-edge", "alpha").unwrap();
    let rows = fact_statuses(&store, "Company hire remote workers", "2026-01-20", false);
    // With the edge invalidated the dependent stands on its own evidence again.
    assert!(rows.iter().any(|(o, s)| o == "hire remote workers" && s == "active"), "edge invalidated by revocation: {rows:?}");
}

// ---------- Commit 3: split feedback, retraction & explain diagnostics ----------


/// C7: stale-premise alerts carry the human subject display name, never the
/// raw internal entity id — including on subject-free queries.
#[test]
fn stale_alert_subject_resolves_display_name() {
    let (_d, mut store) = test_store();
    write_grounded(&mut store, "sa1", "ksa1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "sa2", "ksa2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");
    let out = search_facts(&store, &projects(), "who still lives in Paris?", "2026-02-15", "", false, 10).unwrap();
    assert_eq!(out.stale_premise_alerts.len(), 1, "exactly one alert: {:?}", out.stale_premise_alerts);
    let alert = &out.stale_premise_alerts[0];
    assert_eq!(alert.subject, "Alice", "display name, not ent- id: {alert:?}");
    assert!(!alert.subject.starts_with("ent-"), "never the raw id: {alert:?}");
}


/// D1: historical as_of edge evaluation — a premise superseded by a LATER
/// write was still true inside its interval, so dependents stay active in
/// historical reads and only degrade once the premise actually falls out of
/// validity at as_of.
#[test]
fn historical_asof_keeps_dependent_active_while_premise_valid() {
    let (_d, mut store) = test_store();
    let premise = write_grounded(&mut store, "hp1", "khp1", "Company", "policy_remote_work", "allows remote work",
        "single", "2026-01-01", "2026-01-01");
    let dependent = write_grounded(&mut store, "hd1", "khd1", "Company", "hiring_recommendation", "hire remote workers",
        "single", "2026-01-05", "2026-01-05");
    edge(&mut store, &dependent, &premise, "depends_on");
    // Premise superseded by a February rewrite.
    write_grounded(&mut store, "hp2", "khp2", "Company", "policy_remote_work", "restricts remote work",
        "single", "2026-02-01", "2026-02-01");

    // Historical January as_of: the premise was valid truth, so the
    // dependent must serve as ACTIVE — never needs_recheck.
    let rows = fact_statuses(&store, "Company hire", "2026-01-15", false);
    assert!(rows.iter().any(|(o, s)| o == "hire remote workers" && s == "active"),
        "dependent active in historical january: {rows:?}");
    assert!(!rows.iter().any(|(_, s)| s == "needs_recheck"), "no spurious recheck: {rows:?}");

    // Same through profiles.
    let profiles = profile::build_entity_profiles(&store, &projects(), "Company", "2026-01-15", "", false, 10).unwrap();
    let objects: Vec<&str> = profiles.entity_profiles.iter()
        .flat_map(|p| p.categories.iter().flat_map(|c| c.items.iter().map(|i| i.object.as_str()))).collect();
    assert!(objects.contains(&"hire remote workers"), "profiles surface dependent in january: {objects:?}");

    // February as_of: the premise genuinely fell out of validity — the
    // dependent degrades to stale_dependency.
    let rows = fact_statuses(&store, "Company hire", "2026-02-15", true);
    assert!(rows.iter().any(|(o, s)| o == "hire remote workers" && s == "stale_dependency"),
        "dependent stale once premise truly superseded at as_of: {rows:?}");
}


/// D2(i): future facts are never superseded premises — querying historical
/// as_of before the Berlin write emits zero alerts about Berlin.
#[test]
fn future_facts_never_emit_superseded_premise_alerts() {
    let (_d, mut store) = test_store();
    write_grounded(&mut store, "fa1", "kfa1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "fa2", "kfa2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");

    let out = search_facts(&store, &projects(), "where does Alice live?", "2026-01-15", "", false, 10).unwrap();
    assert!(out.stale_premise_alerts.iter().all(|a| a.superseded_object != "Berlin"),
        "future berlin never a superseded premise: {:?}", out.stale_premise_alerts);
    assert!(out.stale_premise_alerts.is_empty(),
        "nothing is outdated at january as_of: {:?}", out.stale_premise_alerts);

    // And Paris — still valid in january — is not an outdated premise either.
    let out = search_facts(&store, &projects(), "who still lives in Paris?", "2026-01-15", "", false, 10).unwrap();
    assert!(out.stale_premise_alerts.is_empty(),
        "paris is current truth in january, no alert: {:?}", out.stale_premise_alerts);
}


/// D2(ii): a superseded staging-scoped fact never emits alerts during a
/// prod-scoped query.
#[test]
fn staging_premise_never_leaks_into_prod_alerts() {
    let (_d, mut store) = test_store();
    // Both writes scoped "staging": January Paris superseded by February
    // Berlin inside the staging overlay only.
    imp(&mut store, entry("st1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("st2", "a", "alpha", "2026-02-01"), "Alice lives in Berlin.");
    let (pid1, text1) = passage(&store, "st1");
    let (pid2, text2) = passage(&store, "st2");
    let mut w1 = spec("kst1", "Paris", "single", "2026-01-01", vec![support(&pid1, &text1, "Alice lives in Paris")]);
    w1.scope = "staging".into();
    let mut w2 = spec("kst2", "Berlin", "single", "2026-02-01", vec![support(&pid2, &text2, "Alice lives in Berlin")]);
    w2.scope = "staging".into();
    upsert_fact(&mut store, &w1).unwrap();
    upsert_fact(&mut store, &w2).unwrap();

    // In a prod-scoped read the staging overlay is invisible: no facts, and
    // crucially zero stale-premise alerts carrying staging content.
    let out = search_facts(&store, &projects(), "who still lives in Paris?", "2026-02-15", "prod", false, 10).unwrap();
    assert!(out.stale_premise_alerts.is_empty(),
        "staging alert never leaks into prod: {:?}", out.stale_premise_alerts);

    // In the staging read itself the alert fires normally.
    let out = search_facts(&store, &projects(), "who still lives in Paris?", "2026-02-15", "staging", false, 10).unwrap();
    assert_eq!(out.stale_premise_alerts.len(), 1, "staging scope sees its own alert: {:?}", out.stale_premise_alerts);
}


/// Regression 1: dependency budgets are per-root and independent. 300 then
/// 1,000 independent 1-hop chains all stay active; adding unrelated chains
/// never changes existing statuses; one genuinely over-budget wide root and
/// one over-depth chain degrade ONLY their own affected root(s).
#[test]
fn dependency_chain_budgets_are_per_root_and_independent() {
    let (_d, mut store) = test_store();
    let mut dependents: Vec<String> = Vec::new();
    let write_chains = |store: &mut Store, from_batch: usize, batches: usize, dependents: &mut Vec<String>| {
        for batch in from_batch..from_batch + batches {
            let rev = format!("chain-b{batch}");
            let text = format!("Batch {batch} notes. ").repeat(4);
            imp(store, entry(&rev, "a", "alpha", "2026-01-01"), &text);
            let (pid, ptext) = passage(store, &rev);
            for i in 0..50 {
                let idx = batch * 50 + i;
                let premise = batch_fact(store, &pid, &ptext, &format!("cp{idx}"), &format!("ChainPremise{idx}"), &format!("pv{idx}"));
                let dependent = batch_fact(store, &pid, &ptext, &format!("cd{idx}"), &format!("ChainDep{idx}"), &format!("dv{idx}"));
                edge(store, &dependent, &premise, "depends_on");
                dependents.push(dependent);
            }
        }
    };
    write_chains(&mut store, 0, 6, &mut dependents);
    assert_eq!(dependents.len(), 300);
    for dependent in &dependents {
        assert_eq!(explain_status(&store, dependent, "2026-02-01"), "active", "300-chain dependent active");
    }

    // Extending to 1,000 independent chains never degrades the existing 300.
    write_chains(&mut store, 6, 14, &mut dependents);
    assert_eq!(dependents.len(), 1000);
    for dependent in dependents.iter().step_by(37) {
        assert_eq!(explain_status(&store, dependent, "2026-02-01"), "active", "1,000-chain sample active: {dependent}");
    }
    for dependent in dependents.iter().take(300).step_by(29) {
        assert_eq!(explain_status(&store, dependent, "2026-02-01"), "active", "original chain unaffected: {dependent}");
    }

    // One wide root with 300 direct premises exceeds MAX_EDGE_VISITED (256)
    // in its own subgraph — it alone degrades.
    imp(&mut store, entry("wide-r", "a", "alpha", "2026-01-01"), "Batch wide notes. Batch wide notes.");
    let (wpid, wptext) = passage(&store, "wide-r");
    let wide_root = batch_fact(&mut store, &wpid, &wptext, "wide-root", "WideRoot", "wroot");
    for i in 0..300 {
        let premise = batch_fact(&mut store, &wpid, &wptext, &format!("wp{i}"), &format!("WidePremise{i}"), &format!("wpv{i}"));
        edge(&mut store, &wide_root, &premise, "depends_on");
    }
    assert_eq!(explain_status(&store, &wide_root, "2026-02-01"), "needs_recheck", "wide root over breadth budget");
    for dependent in dependents.iter().take(300).step_by(29) {
        assert_eq!(explain_status(&store, dependent, "2026-02-01"), "active", "unrelated chain unaffected by wide root");
    }

    // One 10-deep chain exceeds MAX_EDGE_DEPTH (8) at depth 9 — only the
    // over-depth root degrades; the second node at depth 8 stays active.
    imp(&mut store, entry("deep-r", "a", "alpha", "2026-01-01"), "Batch deep notes. Batch deep notes.");
    let (dpid, dptext) = passage(&store, "deep-r");
    let mut chain: Vec<String> = Vec::new();
    for i in 0..10 {
        chain.push(batch_fact(&mut store, &dpid, &dptext, &format!("dn{i}"), &format!("DeepNode{i}"), &format!("dnv{i}")));
    }
    for i in 0..9 {
        edge(&mut store, &chain[i], &chain[i + 1], "depends_on");
    }
    assert_eq!(explain_status(&store, &chain[0], "2026-02-01"), "needs_recheck", "over-depth root degrades");
    assert_eq!(explain_status(&store, &chain[1], "2026-02-01"), "active", "depth-8 node stays active");
    assert_eq!(explain_status(&store, &chain[9], "2026-02-01"), "active", "sink stays active");
}


/// Regression 2: an active cycle with a revoked external premise degrades
/// the WHOLE strongly connected component regardless of fact-ID ordering;
/// restoring the premise returns the whole cycle to active.
#[test]
fn dependency_cycle_external_premise_degrades_whole_scc() {
    // Each fact carries its own revision: revoking the external premise must
    // leave the cycle members' own evidence intact, isolating the dependency
    // degradation from evidence loss.
    let scenario = |store: &mut Store, tag: &str, reverse: bool| -> (String, String, String) {
        let write_one = |store: &mut Store, suffix: &str, subject: &str, object: &str| -> String {
            let rev = format!("cyc-{tag}-{suffix}");
            imp(store, entry(&rev, "a", "alpha", "2026-01-01"), &format!("Batch {tag}{suffix} notes. Batch {tag}{suffix} notes."));
            let (pid, ptext) = passage(store, &rev);
            batch_fact(store, &pid, &ptext, &format!("{suffix}{tag}"), subject, object)
        };
        let c = write_one(store, "c", &format!("CycC{tag}"), "cv");
        let (a, b) = if reverse {
            let b = write_one(store, "b", &format!("CycB{tag}"), "bv");
            let a = write_one(store, "a", &format!("CycA{tag}"), "av");
            (a, b)
        } else {
            let a = write_one(store, "a", &format!("CycA{tag}"), "av");
            let b = write_one(store, "b", &format!("CycB{tag}"), "bv");
            (a, b)
        };
        edge(store, &a, &b, "depends_on");
        edge(store, &b, &a, "depends_on");
        edge(store, &a, &c, "depends_on");
        (a, b, c)
    };
    let (_d, mut store) = test_store();
    for (tag, reverse) in [("fwd", false), ("rev", true)] {
        let (a, b, _c) = scenario(&mut store, tag, reverse);
        // Pure active cycle + active external premise: everything active.
        assert_eq!(explain_status(&store, &a, "2026-02-01"), "active", "{tag} A active before revocation");
        assert_eq!(explain_status(&store, &b, "2026-02-01"), "active", "{tag} B active before revocation");
        // Revoking the external premise degrades BOTH cycle members,
        // independent of fact-ID ordering.
        revoke(&store, &format!("cyc-{tag}-c"), "alpha").unwrap();
        assert_eq!(explain_status(&store, &a, "2026-02-01"), "needs_recheck", "{tag} A degraded with cycle");
        assert_eq!(explain_status(&store, &b, "2026-02-01"), "needs_recheck", "{tag} B degraded with cycle");
    }
    // Restoring evidence returns both members of the first cycle to active.
    imp(&mut store, entry("cyc-fwd-r2", "a", "alpha", "2026-02-10"), "Batch fwd notes return. Batch fwd notes return.");
    let (pid2, ptext2) = passage(&store, "cyc-fwd-r2");
    let mut restore = spec_full("cyc-fwd-restore", "CycCfwd", "chainrel", "cv", "multi", "2026-01-01",
        vec![support(&pid2, &ptext2, "Batch")]);
    restore.object_text = "cv".into();
    upsert_fact(&mut store, &restore).unwrap();
    // The restore targets the original fwd scenario's C value/subject.
    let fwd_a = store.conn.query_row(
        "SELECT fact_id FROM facts WHERE subject_entity_id IN (SELECT entity_id FROM entities WHERE canonical_name = 'CycAfwd') LIMIT 1",
        [], |r| r.get::<_, String>(0)).unwrap();
    let fwd_b = store.conn.query_row(
        "SELECT fact_id FROM facts WHERE subject_entity_id IN (SELECT entity_id FROM entities WHERE canonical_name = 'CycBfwd') LIMIT 1",
        [], |r| r.get::<_, String>(0)).unwrap();
    assert_eq!(explain_status(&store, &fwd_a, "2026-02-20"), "active", "restored premise revives A");
    assert_eq!(explain_status(&store, &fwd_b, "2026-02-20"), "active", "restored premise revives B");
}


/// Regression 3a: an invalidated correction (needs_recheck through its own
/// failed premise) must NOT suppress its target.
#[test]
fn invalidated_correction_does_not_suppress_target() {
    let (_d, mut store) = test_store();
    let t = write_grounded(&mut store, "t3a", "kt3a", "Target3a", "works_as", "Engineer", "multi", "2026-01-01", "2026-01-01");
    let p = write_grounded(&mut store, "p3a", "kp3a", "Premise3a", "employs", "Firm", "multi", "2026-01-01", "2026-01-01");
    let c = write_grounded(&mut store, "c3a", "kc3a", "Corrector3a", "works_as", "Manager", "multi", "2026-01-01", "2026-01-01");
    edge(&mut store, &c, &t, "corrects");
    edge(&mut store, &c, &p, "depends_on");
    // Valid correction: target suppressed.
    assert_eq!(explain_status(&store, &t, "2026-02-01"), "superseded", "valid correction suppresses target");
    assert_eq!(explain_status(&store, &c, "2026-02-01"), "active");
    // Invalidate the correction through its premise: the target revives.
    revoke(&store, "p3a", "alpha").unwrap();
    assert_eq!(explain_status(&store, &c, "2026-02-01"), "needs_recheck", "correction invalidated");
    assert_eq!(explain_status(&store, &t, "2026-02-01"), "active", "invalidated correction cannot suppress");
}


/// Regression 3b: an invalidated contradiction endpoint must NOT mark its
/// peer conflicted.
#[test]
fn invalidated_contradiction_does_not_conflict_peer() {
    let (_d, mut store) = test_store();
    let t = write_grounded(&mut store, "t3b", "kt3b", "Target3b", "likes", "chess", "multi", "2026-01-01", "2026-01-01");
    let p = write_grounded(&mut store, "p3b", "kp3b", "Premise3b", "employs", "Firm", "multi", "2026-01-01", "2026-01-01");
    let c = write_grounded(&mut store, "c3b", "kc3b", "Contradicter3b", "likes", "go", "multi", "2026-01-01", "2026-01-01");
    edge(&mut store, &c, &t, "contradicts");
    edge(&mut store, &c, &p, "depends_on");
    assert_eq!(explain_status(&store, &t, "2026-02-01"), "conflicted", "active contradiction conflicts peer");
    revoke(&store, "p3b", "alpha").unwrap();
    assert_eq!(explain_status(&store, &c, "2026-02-01"), "needs_recheck");
    assert_eq!(explain_status(&store, &t, "2026-02-01"), "active", "invalidated endpoint clears conflict");
}


/// Regression 3c: a fact actively suppressed by a valid corrects edge is an
/// inactive premise — dependents degrade; retracting the correction restores
/// both premise and dependent.
#[test]
fn corrected_premise_degrades_dependent_until_correction_retracted() {
    let (_d, mut store) = test_store();
    let t = write_grounded(&mut store, "t3c", "kt3c", "Premise3c", "allows", "remote", "multi", "2026-01-01", "2026-01-01");
    let c = write_grounded(&mut store, "c3c", "kc3c", "Corrector3c", "allows", "office", "multi", "2026-01-01", "2026-01-01");
    let d = write_grounded(&mut store, "d3c", "kd3c", "Dependent3c", "plans", "travel", "multi", "2026-01-01", "2026-01-01");
    edge(&mut store, &c, &t, "corrects");
    edge(&mut store, &d, &t, "depends_on");
    assert_eq!(explain_status(&store, &t, "2026-02-01"), "superseded", "corrected premise suppressed");
    assert_eq!(explain_status(&store, &d, "2026-02-01"), "needs_recheck", "dependent of corrected premise degrades");
    feedback::submit_belief_feedback(&mut store, "alpha", &c, "retract", None, None, vec![], vec![], "withdrawn", "tester").unwrap();
    assert_eq!(explain_status(&store, &t, "2026-02-01"), "active", "retraction revives premise");
    assert_eq!(explain_status(&store, &d, "2026-02-01"), "active", "retraction revives dependent");
}


/// Regression 3d: a correction whose corrector is itself corrected is inert
/// — the original target stays active.
#[test]
fn chained_correction_of_corrector_leaves_target_active() {
    let (_d, mut store) = test_store();
    let t = write_grounded(&mut store, "t3d", "kt3d", "Target3d", "likes", "chess", "multi", "2026-01-01", "2026-01-01");
    let c1 = write_grounded(&mut store, "c13d", "kc13d", "CorrectorOne3d", "likes", "go", "multi", "2026-01-01", "2026-01-01");
    let c2 = write_grounded(&mut store, "c23d", "kc23d", "CorrectorTwo3d", "likes", "shogi", "multi", "2026-01-01", "2026-01-01");
    edge(&mut store, &c1, &t, "corrects");
    edge(&mut store, &c2, &c1, "corrects");
    assert_eq!(explain_status(&store, &t, "2026-02-01"), "active", "corrected corrector cannot suppress");
    assert_eq!(explain_status(&store, &c1, "2026-02-01"), "superseded", "middle correction suppressed");
    assert_eq!(explain_status(&store, &c2, "2026-02-01"), "active");
}


/// Regression 3e: mutual corrects cycles never suppress each other — both
/// members surface deterministically as conflicted.
#[test]
fn mutual_corrections_are_conflicted_not_suppressed() {
    let (_d, mut store) = test_store();
    let c1 = write_grounded(&mut store, "m13e", "km13e", "MutualOne3e", "likes", "chess", "multi", "2026-01-01", "2026-01-01");
    let c2 = write_grounded(&mut store, "m23e", "km23e", "MutualTwo3e", "likes", "go", "multi", "2026-01-01", "2026-01-01");
    edge(&mut store, &c1, &c2, "corrects");
    edge(&mut store, &c2, &c1, "corrects");
    assert_eq!(explain_status(&store, &c1, "2026-02-01"), "conflicted", "mutual correction conflicted, not suppressed");
    assert_eq!(explain_status(&store, &c2, "2026-02-01"), "conflicted", "mutual correction conflicted, not suppressed");
    // Deterministic: repeated evaluation reaches the identical fixed point.
    assert_eq!(explain_status(&store, &c1, "2026-02-01"), "conflicted");
    assert_eq!(explain_status(&store, &c2, "2026-02-01"), "conflicted");
}



/// Regression 8b: the shared slot closure follows truth-affecting edge
/// directions only — informational related_to edges never expand it.
#[test]
fn slot_closure_follows_truth_edges_but_never_related_to() {
    let (_d, mut store) = test_store();
    let a1 = write_grounded(&mut store, "cl-a", "kcla", "ClosureAlice", "lives_in", "Paris", "multi", "2026-01-01", "2026-01-01");
    let p1 = write_grounded(&mut store, "cl-p", "kclp", "ClosurePremise", "employs", "Firm", "multi", "2026-01-01", "2026-01-01");
    let c1 = write_grounded(&mut store, "cl-c", "kclc", "ClosureCorrector", "lives_in", "Lyon", "multi", "2026-01-01", "2026-01-01");
    let x1 = write_grounded(&mut store, "cl-x", "kclx", "ClosureContradicter", "lives_in", "Rome", "multi", "2026-01-01", "2026-01-01");
    let z1 = write_grounded(&mut store, "cl-z", "kclz", "ClosureZed", "lives_in", "Oslo", "multi", "2026-01-01", "2026-01-01");
    edge(&mut store, &a1, &p1, "depends_on");
    edge(&mut store, &c1, &a1, "corrects");
    edge(&mut store, &x1, &a1, "contradicts");
    edge(&mut store, &a1, &z1, "related_to");

    let entity_id: String = store.conn.query_row(
        "SELECT subject_entity_id FROM facts WHERE fact_id = ?1", params![a1], |r| r.get(0)).unwrap();
    let initial: HashSet<crate::facts::truth::FactSlot> = HashSet::from([
        ("alpha".to_string(), entity_id, "lives_in".to_string())]);
    let snapshot = crate::facts::truth::EdgeSnapshot::load(&store).unwrap();
    let eligible = crate::store::eligible_revisions(&store, &projects(), "2026-01-15", "").unwrap();
    let rows = crate::facts::truth::expand_slots_with_edge_closure(&store, initial, &snapshot, &eligible, "").unwrap().facts;
    let ids: HashSet<String> = rows.iter().map(|r| r.fact_id.clone()).collect();
    assert!(ids.contains(&a1), "initial slot loaded");
    assert!(ids.contains(&p1), "depends_on premise loaded");
    assert!(ids.contains(&c1), "incoming corrects loaded");
    assert!(ids.contains(&x1), "contradicts endpoint loaded");
    assert!(!ids.contains(&z1), "related_to never expands the closure");
}


/// Regression 9: a scoped override sharing valid_from with the unscoped base
/// row wins the alert in its scope.
#[test]
fn scoped_override_wins_alert_at_equal_valid_from() {
    let (_d, mut store) = test_store();
    let premise = write_grounded(&mut store, "sw-p", "kswp", "Alice", "allows", "remote", "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "sw-b", "kswb", "Alice", "allows", "office", "single", "2026-02-01", "2026-02-01");
    // prod-scoped override with the SAME valid_from as the unscoped winner.
    imp(&mut store, entry("sw-sr", "a", "alpha", "2026-02-01"), "Alice allows hybrid.");
    let (pid, text) = passage(&store, "sw-sr");
    let s = support(&pid, &text, "Alice allows hybrid");
    let mut scoped = spec_full("ksws", "Alice", "allows", "hybrid", "single", "2026-02-01", vec![s]);
    scoped.scope = "prod".into();
    upsert_fact(&mut store, &scoped).unwrap();
    let dependent = write_grounded(&mut store, "sw-d", "kswd", "Carol", "plans", "visit", "multi", "2026-01-15", "2026-01-15");
    edge(&mut store, &dependent, &premise, "depends_on");

    let out = search_facts(&store, &projects(), "Alice remote", "2026-03-01", "prod", false, 10).unwrap();
    let alerts = &out.stale_premise_alerts;
    assert_eq!(alerts.len(), 1, "one alert in prod scope: {alerts:?}");
    assert_eq!(alerts[0].current_object, "hybrid", "scoped override wins at equal valid_from");
    assert_eq!(alerts[0].superseded_object, "remote");
}


/// Mixed depends_on/corrects cycle: C depends_on T AND C corrects T. The
/// correction suppresses T, which kills C's premise, which inerts the
/// correction — a genuine oscillation. The halt must mark BOTH nodes
/// needs_recheck and — critically — must NOT collapse them out of the row
/// surface: they stay inspectable under include_archived.
#[test]
fn mixed_dependency_correction_cycle_halts_inspectable_needs_recheck() {
    let (_d, mut store) = test_store();
    let t = write_grounded(&mut store, "mc-t", "kmct", "MixedT", "allows", "remote", "multi", "2026-01-01", "2026-01-01");
    let c = write_grounded(&mut store, "mc-c", "kmcc", "MixedC", "allows", "office", "multi", "2026-01-01", "2026-01-01");
    edge(&mut store, &c, &t, "depends_on");
    edge(&mut store, &c, &t, "corrects");
    assert_eq!(explain_status(&store, &c, "2026-02-01"), "needs_recheck", "oscillating corrector unverifiable");
    assert_eq!(explain_status(&store, &t, "2026-02-01"), "needs_recheck", "oscillating target unverifiable");
    // Neither node is collapsed away: both remain inspectable in archived reads.
    let rows = fact_statuses(&store, "MixedC MixedT", "2026-02-01", true);
    assert!(rows.iter().any(|(o, st)| o == "office" && st == "needs_recheck"), "C inspectable: {rows:?}");
    assert!(rows.iter().any(|(o, st)| o == "remote" && st == "needs_recheck"), "T inspectable: {rows:?}");
    // Deterministic across repeated evaluation.
    assert_eq!(explain_status(&store, &c, "2026-02-01"), "needs_recheck");
    assert_eq!(explain_status(&store, &t, "2026-02-01"), "needs_recheck");
}


/// A superseded intermediate premise is a LEAF of the dependency surface:
/// its own transitive past never inflates the dependent's breadth budget.
/// A -> B(superseded) -> 300 historical premises stays stale_dependency,
/// never needs_recheck.
#[test]
fn superseded_premise_transitive_past_never_inflates_breadth() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("breadth-r", "a", "alpha", "2026-01-01"), "Batch breadth notes. Batch breadth notes.");
    let (pid, ptext) = passage(&store, "breadth-r");
    // B is slot-superseded: B1 (single, January) then B2 (single, February)
    // in the same slot — B1 is inactive truth at the March as_of.
    let b1spec = spec_full("bb1fix", "BreadthB", "chainrel", "bv1", "single", "2026-01-01", vec![support(&pid, &ptext, "Batch")]);
    let b2spec = spec_full("bb2", "BreadthB", "chainrel", "bv2", "single", "2026-02-01", vec![support(&pid, &ptext, "Batch")]);
    let b1 = upsert_fact(&mut store, &b1spec).unwrap().fact_id;
    let _b2 = upsert_fact(&mut store, &b2spec).unwrap().fact_id;
    // 300 historical premises hanging off the superseded B1.
    for i in 0..300 {
        let premise = batch_fact(&mut store, &pid, &ptext, &format!("bp{i}"), &format!("BreadthPremise{i}"), &format!("bpv{i}"));
        edge(&mut store, &b1, &premise, "depends_on");
    }
    // A depends on the superseded B1.
    let a = batch_fact(&mut store, &pid, &ptext, "ba", "BreadthA", "av");
    edge(&mut store, &a, &b1, "depends_on");
    assert_eq!(explain_status(&store, &a, "2026-03-01"), "stale_dependency",
        "superseded premise is a leaf — no breadth inflation into needs_recheck");
}


/// Slot siblings cannot reset expansion depth: rows loaded through an
/// expanded slot inherit the slot's depth, so a chain hanging off one
/// sibling is bounded by MAX_EDGE_DEPTH exactly as if the discovering row
/// itself owned the chain.
#[test]
fn slot_siblings_inherit_expansion_depth() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("sib-r", "a", "alpha", "2026-01-01"), "Batch sibling notes. Batch sibling notes.");
    let (pid, ptext) = passage(&store, "sib-r");
    // X depends on A1 (Paris). A1 and A2 share one slot (supersession pair).
    let x = batch_fact(&mut store, &pid, &ptext, "sx", "SibX", "xv");
    let mut a1spec = spec_full("sa1", "SibAlice", "lives_in", "Paris", "single", "2026-01-01", vec![support(&pid, &ptext, "Batch")]);
    a1spec.predicate = "lives_in".into();
    let a1 = upsert_fact(&mut store, &a1spec).unwrap().fact_id;
    let mut a2spec = spec_full("sa2", "SibAlice", "lives_in", "Berlin", "single", "2026-02-01", vec![support(&pid, &ptext, "Batch")]);
    a2spec.predicate = "lives_in".into();
    let a2 = upsert_fact(&mut store, &a2spec).unwrap().fact_id;
    edge(&mut store, &x, &a1, "depends_on");
    // A2 (the sibling that did NOT discover the slot) carries a 12-deep chain.
    let mut chain: Vec<String> = Vec::new();
    for i in 0..12 {
        chain.push(batch_fact(&mut store, &pid, &ptext, &format!("sc{i}"), &format!("SibChain{i}"), &format!("scv{i}")));
    }
    edge(&mut store, &a2, &chain[0], "depends_on");
    for i in 0..11 {
        edge(&mut store, &chain[i], &chain[i + 1], "depends_on");
    }
    // Closure from X's slot: X depth 0, slot(SibAlice) depth 1, chain nodes
    // depth 2..=13. Expansion stops at MAX_EDGE_DEPTH 8 — nodes through
    // chain[6] (depth 8) load, chain[7] (would be depth 9) never does.
    let x_entity: String = store.conn.query_row(
        "SELECT subject_entity_id FROM facts WHERE fact_id = ?1", params![x], |r| r.get(0)).unwrap();
    let initial: HashSet<crate::facts::truth::FactSlot> = HashSet::from([
        ("alpha".to_string(), x_entity, "chainrel".to_string())]);
    let snapshot = crate::facts::truth::EdgeSnapshot::load(&store).unwrap();
    let eligible = crate::store::eligible_revisions(&store, &projects(), "2026-01-15", "").unwrap();
    let rows = crate::facts::truth::expand_slots_with_edge_closure(&store, initial, &snapshot, &eligible, "").unwrap().facts;
    let ids: HashSet<String> = rows.iter().map(|r| r.fact_id.clone()).collect();
    assert!(ids.contains(&a1) && ids.contains(&a2), "both slot siblings load");
    assert!(ids.contains(&chain[0]), "chain head loads: depth 2");
    assert!(ids.contains(&chain[6]), "depth-8 chain node still loads");
    assert!(!ids.contains(&chain[7]), "depth-9 chain node never loads — no sibling depth reset");
    assert!(!ids.contains(&chain[11]), "chain tail never loads");
}


/// N3: closed dependency rings of size 8/9/10/12 materialize completely
/// (condensed depth 0 inside the ring SCC), so search, profiles and explain
/// agree on every member — healthy rings active, externally-broken rings
/// uniformly fail-closed.
#[test]
fn closed_dependency_rings_agree_across_all_read_surfaces() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("n3-r", "a", "alpha", "2026-01-01"), "Batch ring notes. Batch ring notes.");
    let (pid, ptext) = passage(&store, "n3-r");
    // Shared subject, per-member distinct predicate: every member is its own
    // logical slot (the closure must traverse the ring), while one profile
    // query still reaches the whole ring. The shared object token "ringval"
    // makes search recall deterministic and purely lexical.
    let build_ring = |store: &mut Store, size: usize, prefix: &str| -> Vec<String> {
        let mut ids = Vec::new();
        for i in 0..size {
            let f = spec_full(&format!("{prefix}k{i}"), &format!("{prefix}subj"), &format!("relp{i}"),
                &format!("ringval {prefix}{i}"), "multi", "2026-01-01", vec![support(&pid, &ptext, "Batch ring")]);
            ids.push(upsert_fact(store, &f).unwrap().fact_id);
        }
        for i in 0..size {
            edge(store, &ids[i], &ids[(i + 1) % size], "depends_on");
        }
        ids
    };
    let mut ring12: Vec<String> = Vec::new();
    for (size, prefix) in [(8usize, "ring8"), (9, "ring9"), (10, "ring10"), (12, "ring12")] {
        let ids = build_ring(&mut store, size, prefix);
        if size == 12 {
            ring12 = ids.clone();
        }
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(explain_status(&store, id, "2026-02-01"), "active",
                "{prefix} member {i} explains active");
        }
        // Search agreement: every member surfaced active under include_archived.
        let rows = search_facts(&store, &projects(), "ringval", "2026-02-01", "", true, 200).unwrap();
        let member_rows: Vec<_> = rows.facts.iter().filter(|h| ids.contains(&h.fact_id)).collect();
        assert_eq!(member_rows.len(), size, "{prefix} fully materialized in search");
        assert!(member_rows.iter().all(|h| h.status == "active"), "{prefix} all active in search");
    }

    // Break one external premise of the 12-ring: uniform fail-closed across
    // all three surfaces.
    imp(&mut store, entry("n3-ext", "a", "alpha", "2026-01-01"), "Batch external premise.");
    let (eid_text_pid, eptext) = passage(&store, "n3-ext");
    let es = support(&eid_text_pid, &eptext, "Batch external");
    let espec = spec_full("n3e", "RingExternal", "chainrel", "eval", "multi", "2026-01-01", vec![es]);
    let external = upsert_fact(&mut store, &espec).unwrap().fact_id;
    edge(&mut store, &ring12[0], &external, "depends_on");
    revoke(&store, "n3-ext", "alpha").unwrap();

    for (i, id) in ring12.iter().enumerate() {
        assert_eq!(explain_status(&store, id, "2026-02-01"), "needs_recheck",
            "broken ring member {i} explains needs_recheck");
    }
    let rows = search_facts(&store, &projects(), "ringval", "2026-02-01", "", true, 200).unwrap();
    let member_rows: Vec<_> = rows.facts.iter().filter(|h| ring12.contains(&h.fact_id)).collect();
    assert!(member_rows.iter().all(|h| h.status == "needs_recheck"), "search agrees fail-closed: {member_rows:?}");
    let rows_open = search_facts(&store, &projects(), "ringval", "2026-02-01", "", false, 200).unwrap();
    assert!(!rows_open.facts.iter().any(|h| ring12.contains(&h.fact_id)),
        "strict search abstains on broken ring members");
    let prof = crate::facts::profile::build_entity_profiles(&store, &projects(), "ring12subj", "2026-02-01", "", true, 80).unwrap();
    let profiled: usize = prof.entity_profiles.iter()
        .flat_map(|e| e.categories.iter())
        .flat_map(|c| c.items.iter())
        .filter(|item| ring12.contains(&item.fact_id))
        .count();
    assert_eq!(profiled, 12, "profile surfaces all broken members inspectably under include_archived");
    let prof_open = crate::facts::profile::build_entity_profiles(&store, &projects(), "ring12subj", "2026-02-01", "", false, 80).unwrap();
    let profiled_open: usize = prof_open.entity_profiles.iter()
        .flat_map(|e| e.categories.iter())
        .flat_map(|c| c.items.iter())
        .filter(|item| ring12.contains(&item.fact_id))
        .count();
    assert_eq!(profiled_open, 0, "strict profile agrees with strict search — nothing servable");
}


/// N4: same-value restoration inherits the restoring winner's dependency
/// quality. Revoking the winner's own premise degrades the restored dependent
/// too; restoring the premise revives both.
#[test]
fn restoration_inherits_winner_dependency_quality() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("n4-e", "a", "alpha", "2026-01-01"), "External evidence anchor.");
    let (epid, eptext) = passage(&store, "n4-e");
    let e = upsert_fact(&mut store, &spec_full("n4ext", "ExtSubj", "chainrel", "eval", "multi", "2026-01-01",
        vec![support(&epid, &eptext, "External evidence")])).unwrap().fact_id;

    let p1 = write_grounded(&mut store, "n4-jan", "n4p1", "N4User", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let _p2 = write_grounded(&mut store, "n4-feb", "n4p2", "N4User", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");
    let p3 = write_grounded(&mut store, "n4-mar", "n4p3", "N4User", "lives_in", "Paris", "single", "2026-03-01", "2026-03-01");
    let d = write_grounded(&mut store, "n4-dep", "n4d", "N4User", "commutes_from", "Paris", "multi", "2026-01-15", "2026-01-15");
    edge(&mut store, &d, &p1, "depends_on");
    edge(&mut store, &p3, &e, "depends_on");

    assert_eq!(explain_status(&store, &p3, "2026-04-01"), "active");
    assert_eq!(explain_status(&store, &d, "2026-04-01"), "active",
        "restored through healthy winner P3");

    revoke(&store, "n4-e", "alpha").unwrap();
    assert_eq!(explain_status(&store, &p3, "2026-04-01"), "needs_recheck", "winner's premise dead");
    assert_eq!(explain_status(&store, &d, "2026-04-01"), "needs_recheck",
        "restoration inherits the winner's degradation — never a free pass");

    // Restore the external evidence with a fresh revision: both revive.
    imp(&mut store, entry("n4-e2", "a", "alpha", "2026-01-02"), "External evidence anchor.");
    let (epid2, eptext2) = passage(&store, "n4-e2");
    let restored = upsert_fact(&mut store, &spec_full("n4ext2", "ExtSubj", "chainrel", "eval", "multi", "2026-01-01",
        vec![support(&epid2, &eptext2, "External evidence")])).unwrap();
    assert_eq!(restored.status, "merged", "fresh evidence folds into E");
    assert_eq!(explain_status(&store, &p3, "2026-04-01"), "active", "winner healed");
    assert_eq!(explain_status(&store, &d, "2026-04-01"), "active", "dependent healed through restoration");
}


/// N5: mutual correction with one dependency-broken side — the healthy side
/// is cleanly active with zero residual false conflict.
#[test]
fn mutual_correction_with_invalid_side_leaves_clean_active_winner() {
    let (_d, mut store) = test_store();
    let a = write_grounded(&mut store, "n5-ar", "n5a", "N5Alpha", "chainrel", "aval", "multi", "2026-01-01", "2026-01-01");
    let b = write_grounded(&mut store, "n5-br", "n5b", "N5Beta", "chainrel", "bval", "multi", "2026-01-01", "2026-01-01");
    let c = write_grounded(&mut store, "n5-cr", "n5c", "N5Gamma", "chainrel", "cval", "multi", "2026-01-01", "2026-01-01");
    edge(&mut store, &a, &b, "corrects");
    edge(&mut store, &b, &a, "corrects");
    edge(&mut store, &b, &c, "depends_on");

    assert_eq!(explain_status(&store, &a, "2026-02-01"), "conflicted", "mutual correction conflicts while healthy");
    assert_eq!(explain_status(&store, &b, "2026-02-01"), "conflicted");

    revoke(&store, "n5-cr", "alpha").unwrap();
    assert_eq!(explain_status(&store, &b, "2026-02-01"), "needs_recheck", "dependency-broken side degrades");
    assert_eq!(explain_status(&store, &a, "2026-02-01"), "active",
        "surviving side is cleanly active — zero false conflict");
}


/// N7: an 8-edge acyclic correction chain settles exactly alternating
/// active/superseded in one topological pass — zero false needs_recheck from
/// the oscillation guard.
#[test]
fn acyclic_correction_chain_eight_edges_alternates_exactly() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("n7-r", "a", "alpha", "2026-01-01"), "Batch chain notes. Batch chain notes.");
    let (pid, ptext) = passage(&store, "n7-r");
    let mut ids = Vec::new();
    for i in 0..=8 {
        ids.push(batch_fact(&mut store, &pid, &ptext, &format!("n7k{i}"), &format!("N7Subj{i}"), &format!("n7val{i}")));
    }
    for i in 0..8 {
        edge(&mut store, &ids[i], &ids[i + 1], "corrects");
    }
    for (i, id) in ids.iter().enumerate() {
        let expected = if i % 2 == 0 { "active" } else { "superseded" };
        assert_eq!(explain_status(&store, id, "2026-02-01"), expected,
            "chain position {i} must be exactly {expected} — never needs_recheck");
    }
}


/// N8: a root with 300 direct depends_on neighbors is a wide single-frontier
/// hub — the closure refuses to materialize the frontier and every read
/// surface fails closed into the same needs_recheck.
#[test]
fn wide_single_frontier_hub_fails_closed_without_materializing() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("n8-r", "a", "alpha", "2026-01-01"), "Batch wide notes. Batch wide notes.");
    let (pid, ptext) = passage(&store, "n8-r");
    let root = upsert_fact(&mut store, &spec_full("n8root", "WideRoot", "chainrel", "widerval", "multi", "2026-01-01",
        vec![support(&pid, &ptext, "Batch wide")])).unwrap().fact_id;
    for i in 0..300 {
        let premise = batch_fact(&mut store, &pid, &ptext, &format!("n8p{i}"), &format!("WidePremise{i}"), &format!("wpv{i}"));
        edge(&mut store, &root, &premise, "depends_on");
    }
    assert_eq!(explain_status(&store, &root, "2026-02-01"), "needs_recheck", "explain fails closed");
    let rows = search_facts(&store, &projects(), "widerval", "2026-02-01", "", true, 10).unwrap();
    let hit = rows.facts.iter().find(|h| h.fact_id == root).expect("root inspectable under include_archived");
    assert_eq!(hit.status, "needs_recheck", "search agrees");
    let rows_open = search_facts(&store, &projects(), "widerval", "2026-02-01", "", false, 10).unwrap();
    assert!(!rows_open.facts.iter().any(|h| h.fact_id == root), "strict search abstains");
    let prof = crate::facts::profile::build_entity_profiles(&store, &projects(), "WideRoot", "2026-02-01", "", true, 80).unwrap();
    let profiled = prof.entity_profiles.iter()
        .flat_map(|e| e.categories.iter())
        .flat_map(|c| c.items.iter())
        .any(|item| item.fact_id == root);
    assert!(profiled, "profile surfaces the hub inspectably under include_archived");
    let prof_open = crate::facts::profile::build_entity_profiles(&store, &projects(), "WideRoot", "2026-02-01", "", false, 80).unwrap();
    let profiled_open = prof_open.entity_profiles.iter()
        .flat_map(|e| e.categories.iter())
        .flat_map(|c| c.items.iter())
        .any(|item| item.fact_id == root);
    assert!(!profiled_open, "strict profile agrees with strict search");
}


/// (a) Equal-time singleton conflict: a dependent on a temporally
/// conflicted premise degrades to needs_recheck fail-closed, and both the
/// premise and the dependent recover when the rival side is revoked.
#[test]
fn conflicted_temporal_premise_degrades_dependent_and_recovery_restores() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("cpa", "cities", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("cba", "cities", "alpha", "2026-01-01"), "Alice lives in Berlin.");
    let (pp, tp) = passage(&store, "cpa");
    let (pb, tb) = passage(&store, "cba");
    let paris = upsert_fact(&mut store, &spec_full("k-cparis", "Alice", "lives_in", "Paris", "single", "2026-01-01",
        vec![support(&pp, &tp, "Alice lives in Paris")])).unwrap().fact_id;
    upsert_fact(&mut store, &spec_full("k-cberlin", "Alice", "lives_in", "Berlin", "single", "2026-01-01",
        vec![support(&pb, &tb, "Alice lives in Berlin")])).unwrap();
    let dependent = write_grounded(&mut store, "cd1", "k-cd1", "Alice", "recommendation", "visit museums",
        "single", "2026-01-05", "2026-01-05");
    edge(&mut store, &dependent, &paris, "depends_on");

    // Both rival rows are temporally conflicted at the contested instant;
    // the dependent is fail-closed needs_recheck.
    assert_eq!(status_of(&store, "Alice lives_in", "Paris", "2026-01-15").as_deref(), Some("conflicted"),
        "Paris is temporally conflicted");
    assert_eq!(status_of(&store, "Alice recommendation", "visit museums", "2026-01-15").as_deref(), Some("needs_recheck"),
        "dependent of conflicted premise degrades fail-closed");

    // Revoking the Berlin evidence resolves the conflict in Paris's favor:
    // BOTH the premise and the dependent recover in the same pipeline.
    revoke(&store, "cba", "alpha").unwrap();
    assert_eq!(status_of(&store, "Alice lives_in", "Paris", "2026-01-15").as_deref(), Some("active"),
        "Paris heals to active");
    assert_eq!(status_of(&store, "Alice recommendation", "visit museums", "2026-01-15").as_deref(), Some("active"),
        "dependent recovers once the conflict resolves");
}


/// (b) Explicit contradicts edge: the dependent of a contradicted premise
/// degrades to needs_recheck; retracting the contradicting side recovers
/// both.
#[test]
fn contradicted_premise_degrades_dependent_and_retraction_recovers() {
    let (_d, mut store) = test_store();
    let premise = write_grounded(&mut store, "xp1", "k-xp1", "Alice", "likes", "coffee",
        "single", "2026-01-01", "2026-01-01");
    // The contradicting claim lives in an unrelated slot so no temporal
    // confliction pollutes the edge-composition semantics under test.
    let contra = write_grounded(&mut store, "xp2", "k-xp2", "Bob", "likes", "tea",
        "single", "2026-01-01", "2026-01-01");
    let dependent = write_grounded(&mut store, "xp3", "k-xp3", "Alice", "recommendation", "buy coffee beans",
        "single", "2026-01-05", "2026-01-05");
    edge(&mut store, &dependent, &premise, "depends_on");
    edge(&mut store, &contra, &premise, "contradicts");

    assert_eq!(status_of(&store, "Alice likes", "coffee", "2026-01-15").as_deref(), Some("conflicted"),
        "contradicted premise surfaces conflicted");
    assert_eq!(status_of(&store, "Alice recommendation", "buy coffee beans", "2026-01-15").as_deref(), Some("needs_recheck"),
        "dependent of contradicted premise degrades fail-closed");

    feedback::submit_belief_feedback(
        &mut store, "alpha", &contra, "retract", None, None, vec![], vec![], "withdrawn objection", "tester").unwrap();
    assert_eq!(status_of(&store, "Alice likes", "coffee", "2026-01-15").as_deref(), Some("active"),
        "premise heals once the contradicting side is retracted");
    assert_eq!(status_of(&store, "Alice recommendation", "buy coffee beans", "2026-01-15").as_deref(), Some("active"),
        "dependent recovers with the premise");
}


/// (c) A temporally conflicted corrector cannot suppress its target.
#[test]
fn temporally_conflicted_corrector_never_suppresses_target() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("cc1", "cities", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("cc2", "cities", "alpha", "2026-01-01"), "Alice lives in Berlin.");
    let (pp, tp) = passage(&store, "cc1");
    let (pb, tb) = passage(&store, "cc2");
    let corrector = upsert_fact(&mut store, &spec_full("k-ccparis", "Alice", "lives_in", "Paris", "single", "2026-01-01",
        vec![support(&pp, &tp, "Alice lives in Paris")])).unwrap().fact_id;
    upsert_fact(&mut store, &spec_full("k-ccberlin", "Alice", "lives_in", "Berlin", "single", "2026-01-01",
        vec![support(&pb, &tb, "Alice lives in Berlin")])).unwrap();
    let target = write_grounded(&mut store, "ct1", "k-ct1", "Carol", "likes", "tea",
        "single", "2026-01-01", "2026-01-01");
    edge(&mut store, &corrector, &target, "corrects");

    assert_eq!(status_of(&store, "Alice lives_in", "Paris", "2026-01-15").as_deref(), Some("conflicted"),
        "corrector is temporally conflicted");
    assert_eq!(status_of(&store, "Carol likes", "tea", "2026-01-15").as_deref(), Some("active"),
        "conflicted corrector never suppresses its target");
}

// ---------- 4-assertion 24-permutation timeline invariance ----------


/// The full deterministic matrix: every scenario runs bare and with a
/// disconnected unrelated component attached, proving zero cross-component
/// interference, with consumer parity asserted on every scenario.
#[test]
fn reference_model_matrix_matches_all_consumer_surfaces() {
    for scenario in reference_scenarios() {
        run_reference_scenario(&scenario, false);
        run_reference_scenario(&scenario, true);
    }
}


/// Evidence revocation and restoration move a dependent across the truth
/// table deterministically: healthy, degraded on revocation, recovered on
/// re-grounding — the exact transitions the reference resolver predicts for
/// each evidence state.
#[test]
fn reference_model_revoke_and_restore_transitions() {
    let (_d, mut store) = test_store();
    let premise = write_grounded(&mut store, "rr-p", "k-rrp", "RsRevSubj", "chainrel", "rrval premise",
        "multi", "2026-01-01", "2026-01-01");
    let dependent = write_grounded(&mut store, "rr-d", "k-rrd", "RsRevDep", "chainrel", "rrval dependent",
        "multi", "2026-01-02", "2026-01-02");
    edge(&mut store, &dependent, &premise, "depends_on");

    // Healthy baseline: reference resolves both active.
    let facts = || vec![
        RefFact { subject: "RsRevSubj", predicate: "chainrel", object: "rrval premise", day: 1, single: false, revoked: false },
        RefFact { subject: "RsRevDep", predicate: "chainrel", object: "rrval dependent", day: 2, single: false, revoked: false },
    ];
    let edges = [(1usize, 0usize, "depends_on")];
    assert_eq!(reference_resolve(&facts(), &edges), vec!["active", "active"]);
    assert_eq!(explain_status(&store, &dependent, "2026-03-01"), "active");

    // Revoke the premise's evidence: reference predicts needs_recheck.
    revoke(&store, "rr-p", "alpha").unwrap();
    let mut revoked_facts = facts();
    revoked_facts[0].revoked = true;
    assert_eq!(reference_resolve(&revoked_facts, &edges)[1], "needs_recheck");
    assert_eq!(explain_status(&store, &dependent, "2026-03-01"), "needs_recheck");

    // Restore with fresh evidence: reference predicts recovery.
    imp(&mut store, entry("rr-p2", "a", "alpha", "2026-01-03"), "RsRevSubj rrval premise.");
    let (pid2, ptext2) = passage(&store, "rr-p2");
    let restored = upsert_fact(&mut store, &spec_full("k-rrp2", "RsRevSubj", "chainrel", "rrval premise",
        "multi", "2026-01-01", vec![support(&pid2, &ptext2, "RsRevSubj rrval premise")])).unwrap();
    assert_eq!(restored.status, "merged", "fresh evidence folds into the premise fact");
    assert_eq!(reference_resolve(&facts(), &edges), vec!["active", "active"]);
    assert_eq!(explain_status(&store, &dependent, "2026-03-01"), "active", "dependent recovers with restored evidence");
}


/// Shared correction-hub fixture: one target fact plus `count` independent
/// active correctors, each in its own slot, each carrying a valid corrects
/// edge into the target. The closure breadth boundary sits exactly at 256
/// correctors — the expansion frontier equals MAX_EDGE_VISITED there.
fn correction_hub(store: &mut Store, pid: &str, ptext: &str, count: usize) -> (String, Vec<String>) {
    let sp = support(pid, ptext, "Target");
    let targetf = spec_full("hub-target", "HubTarget", "endorses", "old-plan", "multi", "2026-01-01", vec![sp]);
    let target = upsert_fact(store, &targetf).unwrap().fact_id;
    let mut correctors = Vec::new();
    for i in 0..count {
        let sp = support(pid, ptext, "Target");
        let f = spec_full(&format!("hub-c{i}"), &format!("HubCorrector{i}"), "disproves",
            &format!("reason{i}"), "multi", "2026-01-01", vec![sp]);
        let corrector = upsert_fact(store, &f).unwrap().fact_id;
        edge(store, &corrector, &target, "corrects");
        correctors.push(corrector);
    }
    (target, correctors)
}


/// A3 exactness, below the boundary: 256 active correctors fit the breadth
/// budget exactly, so the closure materializes all of them and correction
/// suppression computes fully — search, profile and explain all suppress
/// the target.
#[test]
fn correction_breadth_256_preserves_suppression() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("cb256", "a", "alpha", "2026-01-01"), "Target correction hub evidence.");
    let (pid, ptext) = passage(&store, "cb256");
    let (target, _correctors) = correction_hub(&mut store, &pid, &ptext, 256);
    assert_eq!(explain_status(&store, &target, "2026-01-15"), "superseded",
        "256 correctors inside the budget suppress the target in explain");
    let rows = search_facts(&store, &projects(), "old-plan", "2026-01-15", "", true, 50).unwrap();
    let hit = rows.facts.iter().find(|h| h.fact_id == target);
    assert!(hit.is_none_or(|h| h.status == "superseded"), "search suppresses: {:?}", hit.map(|h| h.status.as_str()));
    let prof = crate::facts::profile::build_entity_profiles(&store, &projects(), "HubTarget", "2026-01-15", "", false, 80).unwrap();
    let rendered = serde_json::to_string(&prof).unwrap_or_default();
    assert!(!rendered.contains("old-plan") || rendered.contains("superseded"),
        "profile never presents the corrected value as active");
}


/// A2 fail-closed, above the boundary: the 257-wide correction frontier
/// exceeds the breadth budget, so correction information is genuinely
/// missing — the target must NEVER stay active on truncated evidence.
/// Explain reports needs_recheck, the profile contracts to
/// insufficient_context, and a disconnected unrelated entity in the same
/// store is completely unaffected.
#[test]
fn correction_breadth_257_never_resurrects_target() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("cb257", "a", "alpha", "2026-01-15"), "Target correction hub evidence.");
    let (pid, ptext) = passage(&store, "cb257");
    let (target, _correctors) = correction_hub(&mut store, &pid, &ptext, 257);
    // Disconnected control: shares the store, shares no edges.
    let sp = support(&pid, &ptext, "Target");
    let controlf = spec_full("control-fact", "ControlEntity", "likes", "tea", "multi", "2026-01-01", vec![sp]);
    let control = upsert_fact(&mut store, &controlf).unwrap().fact_id;

    let explain = explain_status(&store, &target, "2026-01-15");
    assert_eq!(explain, "needs_recheck", "truncated correction never leaves the target active: {explain}");
    let prof = crate::facts::profile::build_entity_profiles(&store, &projects(), "HubTarget", "2026-01-15", "", false, 80).unwrap();
    assert_eq!(prof.status, "insufficient_context", "no active belief survives for the truncated target: {}", prof.status);
    let rows = search_facts(&store, &projects(), "old-plan", "2026-01-15", "", false, 50).unwrap();
    assert!(rows.facts.iter().all(|h| h.fact_id != target || h.status != "active"),
        "search never presents the target as active: {:?}", rows.facts.iter().map(|h| (&h.fact_id, &h.status)).collect::<Vec<_>>());
    // Independence: the disconnected control is active in every consumer.
    assert_eq!(explain_status(&store, &control, "2026-01-15"), "active", "unaffected control stays active in explain");
    let rows = search_facts(&store, &projects(), "tea", "2026-01-15", "", false, 50).unwrap();
    assert!(rows.facts.iter().any(|h| h.fact_id == control && h.status == "active"), "control active in search");
    let prof = crate::facts::profile::build_entity_profiles(&store, &projects(), "ControlEntity", "2026-01-15", "", false, 80).unwrap();
    assert_eq!(prof.status, "ok", "control profile unaffected: {}", prof.status);
}


/// A2 fail-closed for contradiction: 257 active contradictors overwhelm the
/// closure breadth identically — the target must never read as active.
#[test]
fn contradiction_breadth_257_never_resurrects_target() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("xb257", "a", "alpha", "2026-01-15"), "Target contradiction hub evidence.");
    let (pid, ptext) = passage(&store, "xb257");
    let sp = support(&pid, &ptext, "Target");
    let targetf = spec_full("xhub-target", "XHubTarget", "endorses", "old-plan", "multi", "2026-01-01", vec![sp]);
    let target = upsert_fact(&mut store, &targetf).unwrap().fact_id;
    for i in 0..257 {
        let sp = support(&pid, &ptext, "Target");
        let f = spec_full(&format!("xhub-c{i}"), &format!("XHubPeer{i}"), "rejects",
            &format!("reason{i}"), "multi", "2026-01-01", vec![sp]);
        let peer = upsert_fact(&mut store, &f).unwrap().fact_id;
        edge(&mut store, &peer, &target, "contradicts");
    }
    let explain = explain_status(&store, &target, "2026-01-15");
    assert_ne!(explain, "active", "truncated contradiction never leaves the target active: {explain}");
    assert_eq!(explain, "needs_recheck", "fail-closed status is needs_recheck: {explain}");
    let prof = crate::facts::profile::build_entity_profiles(&store, &projects(), "XHubTarget", "2026-01-15", "", false, 80).unwrap();
    assert_ne!(prof.status, "ok", "profile never presents the truncated target as healthy");
}


/// Ring-at-depth boundary fixture: a leading acyclic depends_on chain of
/// `chain_nodes` nodes feeding a closed 2-node dependency ring. Returns the
/// chain head fact id (the dependent everything hangs off).
fn chain_into_ring(store: &mut Store, pid: &str, ptext: &str, prefix: &str, chain_nodes: usize) -> String {
    let mut ids = Vec::new();
    for i in 0..chain_nodes {
        let sp = support(pid, ptext, "Chain");
        let f = spec_full(&format!("{prefix}-n{i}"), &format!("{prefix}subj{i}"), "needs",
            &format!("stage{i}"), "multi", "2026-01-01", vec![sp]);
        ids.push(upsert_fact(store, &f).unwrap().fact_id);
    }
    let mut ring_ids = Vec::new();
    for i in 0..2 {
        let sp = support(pid, ptext, "Chain");
        let f = spec_full(&format!("{prefix}-ring{i}"), &format!("{prefix}ringsubj{i}"), "needs",
            &format!("ringstage{i}"), "multi", "2026-01-01", vec![sp]);
        ring_ids.push(upsert_fact(store, &f).unwrap().fact_id);
    }
    for w in ids.windows(2) {
        edge(store, &w[0], &w[1], "depends_on");
    }
    edge(store, ids.last().unwrap(), &ring_ids[0], "depends_on");
    edge(store, &ring_ids[0], &ring_ids[1], "depends_on");
    edge(store, &ring_ids[1], &ring_ids[0], "depends_on");
    ids[0].clone()
}


fn ring_consumer_statuses(store: &Store, head: &str, object: &str, subject: &str, as_of: &str) -> (String, String, String) {
    ring_consumer_statuses_archived(store, head, object, subject, as_of, false)
}


/// Degraded rows are inspectable only under include_archived — the above-cap
/// arm reads with it so needs_recheck is visible instead of merely absent.
fn ring_consumer_statuses_archived(store: &Store, head: &str, object: &str, subject: &str, as_of: &str, include_archived: bool) -> (String, String, String) {
    let explain = explain_status(store, head, as_of);
    let rows = search_facts(store, &projects(), object, as_of, "", include_archived, 50).unwrap();
    let search = rows.facts.iter().find(|h| h.fact_id == head).map(|h| h.status.clone()).unwrap_or_else(|| "<absent>".into());
    let prof = crate::facts::profile::build_entity_profiles(store, &projects(), subject, as_of, "", false, 80).unwrap();
    let rendered = serde_json::to_string(&prof).unwrap_or_default();
    let profile = if prof.status != "ok" {
        prof.status.clone()
    } else if rendered.contains(&format!("\"{object}\"")) || rendered.contains(object) {
        "active".to_string()
    } else {
        "<absent>".to_string()
    };
    (explain, search, profile)
}


/// A3 exactness below the cap: the ring closes at condensed depth 7 —
/// strictly below the budget — so every consumer agrees active.
#[test]
fn dependency_ring_one_below_depth_limit() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ring-lo", "a", "alpha", "2026-01-15"), "Chain ring evidence.");
    let (pid, ptext) = passage(&store, "ring-lo");
    let head = chain_into_ring(&mut store, &pid, &ptext, "rlo", 7);
    let (explain, search, profile) = ring_consumer_statuses(&store, &head, "stage0", "rlosubj0", "2026-01-15");
    assert_eq!(explain, "active", "explain active below the cap: {explain}");
    assert_eq!(search, "active", "search agrees: {search}");
    assert_eq!(profile, "active", "profile agrees: {profile}");
}


/// A3 exactness AT the cap: the ring enters at condensed depth exactly
/// MAX_EDGE_DEPTH — intra-ring zero-cost edges must still expand completely
/// (8 + 0 = 8 is never rejected), so the intact ring evaluates healthy and
/// every consumer agrees active.
#[test]
fn dependency_ring_exactly_at_depth_limit() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ring-eq", "a", "alpha", "2026-01-15"), "Chain ring evidence.");
    let (pid, ptext) = passage(&store, "ring-eq");
    let head = chain_into_ring(&mut store, &pid, &ptext, "req", 8);
    let (explain, search, profile) = ring_consumer_statuses(&store, &head, "stage0", "reqsubj0", "2026-01-15");
    assert_eq!(explain, "active", "explain active exactly at the cap — zero-cost ring edges expand: {explain}");
    assert_eq!(search, "active", "search agrees: {search}");
    assert_eq!(profile, "active", "profile agrees: {profile}");
}


/// A3 exactness above the cap: the ring-entering edge crosses the depth
/// budget — the ring never materializes, the missing premise degrades the
/// chain fail-closed, and every consumer agrees needs_recheck.
#[test]
fn dependency_ring_one_above_depth_limit() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ring-hi", "a", "alpha", "2026-01-15"), "Chain ring evidence.");
    let (pid, ptext) = passage(&store, "ring-hi");
    let head = chain_into_ring(&mut store, &pid, &ptext, "rhi", 9);
    let (explain, search, profile) = ring_consumer_statuses_archived(&store, &head, "stage0", "rhisubj0", "2026-01-15", true);
    assert_eq!(explain, "needs_recheck", "explain fail-closed above the cap: {explain}");
    assert_eq!(search, "needs_recheck", "search agrees fail-closed: {search}");
    assert!(profile != "active", "profile never presents the truncated chain as active: {profile}");
}


/// Full-table truth statuses exactly as search resolves them: the reference
/// surface every closure-narrowed read must agree with.
fn full_table_statuses(store: &Store, as_of: &str) -> std::collections::HashMap<String, String> {
    full_table_statuses_scoped(store, as_of, "")
}

/// F7 ground truth: per-row effective statuses resolved directly through
/// full-table `resolve_truth` in the given read scope — the semantic
/// oracle of complete evaluation, upstream of every consumer projection.
fn full_table_statuses_scoped(store: &Store, as_of: &str, scope: &str) -> std::collections::HashMap<String, String> {
    let eligible = crate::store::eligible_revisions(store, &projects(), as_of, scope).unwrap();
    let as_of_epoch = unix_seconds_from_iso(as_of).unwrap();
    let mut facts = crate::facts::query::load_all_facts(store).unwrap();
    let snapshot = crate::facts::truth::EdgeSnapshot::load(store).unwrap();
    let _truth = crate::facts::truth::resolve_truth(store, &mut facts, &eligible, as_of_epoch, scope, &snapshot).unwrap();
    facts.iter().map(|f| (f.fact_id.clone(), f.status.clone())).collect()
}


/// Assert explain's closure-narrowed truth equals full-table truth for every
/// fact — the targeted read can never disagree with the global read.
fn assert_targeted_matches_full(store: &Store, fact_ids: &[String], as_of: &str, label: &str) {
    let full = full_table_statuses(store, as_of);
    for id in fact_ids {
        let targeted = explain_status(store, id, as_of);
        let full_status = full.get(id).map(String::as_str).unwrap_or("<missing>");
        // Pointwise validity filtering mirrors the consumer contract exactly:
        // rows whose interval closed before as_of are not explainable as
        // active regardless — the comparison is over the shared effective
        // status vocabulary.
        assert_eq!(targeted, full_status, "{label}: targeted explain diverges from full-table truth for {id}");
    }
}


/// Targeted-vs-full equivalence matrix: chains, cyclic components, boundary
/// rings, wide corrections, mixed correction+dependency, restored premises
/// and disconnected components must all resolve identically through the
/// closure-narrowed explain read and the full-table search read.
#[test]
fn targeted_explain_matches_full_table_resolution_matrix() {
    let as_of = "2026-01-15";

    // 1. Plain acyclic chain.
    {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("mx-chain", "a", "alpha", "2026-01-01"), "Matrix chain evidence.");
        let (pid, ptext) = passage(&store, "mx-chain");
        let mut ids = Vec::new();
        for i in 0..4 {
            let sp = support(&pid, &ptext, "Matrix");
            let f = spec_full(&format!("mxc{i}"), &format!("MxChainSubj{i}"), "needs", &format!("stage{i}"), "multi", "2026-01-01", vec![sp]);
            ids.push(upsert_fact(&mut store, &f).unwrap().fact_id);
        }
        for w in ids.windows(2) {
            edge(&mut store, &w[0], &w[1], "depends_on");
        }
        assert_targeted_matches_full(&store, &ids, as_of, "chain");
    }

    // 2. Cyclic dependency component.
    {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("mx-cyc", "a", "alpha", "2026-01-01"), "Matrix cycle evidence.");
        let (pid, ptext) = passage(&store, "mx-cyc");
        let mut ids = Vec::new();
        for i in 0..3 {
            let sp = support(&pid, &ptext, "Matrix");
            let f = spec_full(&format!("mxcy{i}"), &format!("MxCycSubj{i}"), "needs", &format!("stage{i}"), "multi", "2026-01-01", vec![sp]);
            ids.push(upsert_fact(&mut store, &f).unwrap().fact_id);
        }
        edge(&mut store, &ids[0], &ids[1], "depends_on");
        edge(&mut store, &ids[1], &ids[2], "depends_on");
        edge(&mut store, &ids[2], &ids[0], "depends_on");
        assert_targeted_matches_full(&store, &ids, as_of, "cycle");
    }

    // 3. Boundary ring at the exact depth cap.
    {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("mx-ring", "a", "alpha", "2026-01-01"), "Chain matrix ring evidence.");
        let (pid, ptext) = passage(&store, "mx-ring");
        let head = chain_into_ring(&mut store, &pid, &ptext, "mxr", 8);
        let all: Vec<String> = crate::facts::query::load_all_facts(&store).unwrap().iter().map(|f| f.fact_id.clone()).collect();
        assert!(all.contains(&head));
        assert_targeted_matches_full(&store, &all, as_of, "boundary-ring");
    }

    // 4. Wide correction exactly inside the breadth budget.
    {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("mx-wide", "a", "alpha", "2026-01-01"), "Target matrix correction evidence.");
        let (pid, ptext) = passage(&store, "mx-wide");
        let (target, correctors) = correction_hub(&mut store, &pid, &ptext, 256);
        let mut all = correctors.clone();
        all.push(target.clone());
        assert_targeted_matches_full(&store, &all, as_of, "wide-correction");
    }

    // 5. Mixed correction + dependency: corrector depends on a premise;
    // revoking the premise cascades into the correction surface.
    {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("mx-mix", "a", "alpha", "2026-01-01"), "Matrix mixed evidence.");
        let (pid, ptext) = passage(&store, "mx-mix");
        let sp = support(&pid, &ptext, "Matrix");
        let targetf = spec_full("mxm-target", "MxMixTarget", "endorses", "plan", "multi", "2026-01-01", vec![sp.clone()]);
        let target = upsert_fact(&mut store, &targetf).unwrap().fact_id;
        let cf = spec_full("mxm-corr", "MxMixCorrector", "disproves", "plan", "multi", "2026-01-01", vec![sp.clone()]);
        let corrector = upsert_fact(&mut store, &cf).unwrap().fact_id;
        let premise = write_grounded(&mut store, "mx-mix-premise", "mxm-prem", "MxMixPremise",
            "exists", "foundation", "multi", "2026-01-01", "2026-01-01");
        edge(&mut store, &corrector, &target, "corrects");
        edge(&mut store, &corrector, &premise, "depends_on");
        let participants = [target.clone(), corrector];
        assert_targeted_matches_full(&store, &participants, as_of, "mixed-correction-dependency before revocation");
        assert_eq!(explain_status(&store, &target, as_of), "superseded");
        revoke(&store, "mx-mix-premise", "alpha").unwrap();
        assert_targeted_matches_full(&store, &participants, as_of, "mixed-correction-dependency after revocation");
        assert_eq!(explain_status(&store, &target, as_of), "active");
        assert_eq!(explain_status(&store, &premise, as_of), "unsupported_or_revoked");
    }

    // 6. The Berlin interval interrupts the dependency on Paris before a
    // distinct Paris row restores the value.
    {
        let (_d, mut store) = test_store();
        let old_id = write_grounded(&mut store, "mx-rest-old", "mxr-old", "MxRestPremise",
            "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
        write_grounded(&mut store, "mx-rest-interrupt", "mxr-interrupt", "MxRestPremise",
            "lives_in", "Berlin", "single", "2026-01-02", "2026-01-02");
        let new_id = write_grounded(&mut store, "mx-rest-new", "mxr-new", "MxRestPremise",
            "lives_in", "Paris", "single", "2026-01-03", "2026-01-03");
        assert_ne!(old_id, new_id);
        let dependent = write_grounded(&mut store, "mx-rest-dependent", "mxr-dep", "MxRestDependent",
            "visits", "premise-city", "multi", "2026-01-01", "2026-01-01");
        edge(&mut store, &dependent, &old_id, "depends_on");
        assert_targeted_matches_full(&store, std::slice::from_ref(&dependent), "2026-01-02", "interrupted-premise");
        assert_eq!(explain_status(&store, &dependent, "2026-01-02"), "stale_dependency");
        assert_targeted_matches_full(&store, &[old_id, new_id, dependent.clone()], "2026-01-05", "restored-premise");
        assert_eq!(explain_status(&store, &dependent, "2026-01-05"), "active");
    }

    // 7. Disconnected components: two independent graphs share the store —
    // neither side may perturb the other's targeted truth.
    {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("mx-disc", "a", "alpha", "2026-01-01"), "Matrix disconnected evidence.");
        let (pid, ptext) = passage(&store, "mx-disc");
        let sp = support(&pid, &ptext, "Matrix");
        let af = spec_full("mxd-a", "MxDiscA", "needs", "bval", "multi", "2026-01-01", vec![sp.clone()]);
        let a = upsert_fact(&mut store, &af).unwrap().fact_id;
        let bf = spec_full("mxd-b", "MxDiscB", "exists", "bthing", "multi", "2026-01-01", vec![sp.clone()]);
        let b = upsert_fact(&mut store, &bf).unwrap().fact_id;
        edge(&mut store, &a, &b, "depends_on");
        // Independent correction pair sharing nothing.
        let tf = spec_full("mxd-t", "MxDiscTarget", "endorses", "tplan", "multi", "2026-01-01", vec![sp.clone()]);
        let t = upsert_fact(&mut store, &tf).unwrap().fact_id;
        let cf = spec_full("mxd-c", "MxDiscCorr", "disproves", "tplan", "multi", "2026-01-01", vec![sp]);
        let c = upsert_fact(&mut store, &cf).unwrap().fact_id;
        edge(&mut store, &c, &t, "corrects");
        assert_targeted_matches_full(&store, &[a, b, t, c], as_of, "disconnected");
    }
}

fn scoped_edge_fixture(store: &mut Store, edge_type: &str, source_scope: &str, target_scope: &str) -> (String, String) {
    imp(store, entry("scoped-edges", "a", "alpha", "2026-01-01"), "ReadScopeSource ReadScopeTarget evidence.");
    let (pid, text) = passage(store, "scoped-edges");
    let mut source = spec_full("scope-source", "ReadScopeSource", "endorses", "new plan", "multi",
        "2026-01-01", vec![support(&pid, &text, "ReadScopeSource")]);
    source.scope = source_scope.into();
    let mut target = spec_full("scope-target", "ReadScopeTarget", "offers", "old plan", "multi",
        "2026-01-01", vec![support(&pid, &text, "ReadScopeTarget")]);
    target.scope = target_scope.into();
    let source_id = upsert_fact(store, &source).unwrap().fact_id;
    let target_id = upsert_fact(store, &target).unwrap().fact_id;
    edge(store, &source_id, &target_id, edge_type);
    (source_id, target_id)
}

fn assert_scoped_consumers(store: &Store, id: &str, subject: &str, scope: &str, expected: &str) {
    let as_of = "2026-01-15";
    let request = explain::ExplainRequest {
        fact_id: Some(id.into()), subject: None, predicate: None,
        query: None, as_of: Some(as_of.into()), scope: Some(scope.into()),
            include_metrics: false,
    };
    let response = explain::explain_fact(store, &projects(), &request).unwrap();
    assert_eq!(response.belief_status.as_deref(), Some(expected), "explain scope {scope:?}");
    let results = search_facts(store, &projects(), subject, as_of, scope, true, 50).unwrap();
    let hit = results.facts.iter().find(|hit| hit.fact_id == id);
    if expected == "superseded" {
        assert!(hit.is_none(), "search must withhold collapsed correction in {scope:?}");
    } else {
        assert_eq!(hit.map(|hit| hit.status.as_str()), Some(expected), "search scope {scope:?}");
    }
    let profile = profile::build_entity_profiles(store, &projects(), subject, as_of, scope, false, 80).unwrap();
    let item = profile.entity_profiles.iter().flat_map(|entity| &entity.categories)
        .flat_map(|category| &category.items).find(|item| item.fact_id == id);
    assert_eq!(item.is_some(), expected == "active", "profile scope {scope:?}");
}

#[test]
fn staging_corrector_cannot_suppress_production() {
    let (_dir, mut store) = test_store();
    let (corrector, target) = scoped_edge_fixture(&mut store, "corrects", "staging", "");
    assert_scoped_consumers(&store, &target, "ReadScopeTarget", "prod", "active");
    assert_scoped_consumers(&store, &target, "ReadScopeTarget", "", "active");
    assert_scoped_consumers(&store, &target, "ReadScopeTarget", "STAGING", "superseded");

    // Truncating the staging corrector's premises cannot affect either read
    // where that corrector is inapplicable.
    imp(&mut store, entry("scoped-premises", "a", "alpha", "2026-01-01"), "Batch scoped premises.");
    let (pid, text) = passage(&store, "scoped-premises");
    for i in 0..=edges::MAX_EDGE_VISITED {
        let name = format!("ScopedPremise{i}");
        let premise = batch_fact(&mut store, &pid, &text, &name, &name, "premise");
        edge(&mut store, &corrector, &premise, "depends_on");
    }
    assert_scoped_consumers(&store, &target, "ReadScopeTarget", "prod", "active");
    assert_scoped_consumers(&store, &target, "ReadScopeTarget", "", "active");
    assert_eq!(explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(target), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: Some("staging".into()),
            include_metrics: false,
    }).unwrap().belief_status.as_deref(), Some("needs_recheck"));
}

#[test]
fn scoped_contradiction_against_global_fact() {
    let (_dir, mut store) = test_store();
    let (_, target) = scoped_edge_fixture(&mut store, "contradicts", "staging", "");
    for (scope, expected) in [("prod", "active"), ("", "active"), ("staging", "conflicted")] {
        assert_scoped_consumers(&store, &target, "ReadScopeTarget", scope, expected);
    }
}

#[test]
fn prod_dependent_on_staging_only_premise_fails_closed() {
    let (_dir, mut store) = test_store();
    let (dependent, _) = scoped_edge_fixture(&mut store, "depends_on", "prod", "staging");
    for scope in ["prod", ""] {
        assert_scoped_consumers(&store, &dependent, "ReadScopeSource", scope, "needs_recheck");
    }
}

#[test]
fn unscoped_global_correction_applies_across_all_scopes() {
    for target_scope in ["prod", "staging", ""] {
        let (_dir, mut store) = test_store();
        let (_, target) = scoped_edge_fixture(&mut store, "corrects", "", target_scope);
        assert_scoped_consumers(&store, &target, "ReadScopeTarget", "", "superseded");
        for scope in ["prod", "staging"] {
            if target_scope.is_empty() || scope == target_scope {
                assert_scoped_consumers(&store, &target, "ReadScopeTarget", scope, "superseded");
            }
        }
    }
}

#[test]
fn scoped_slot_winner_cannot_restore_premise_in_unscoped_read() {
    let (_dir, mut store) = test_store();
    let old = write_grounded(&mut store, "scope-old", "scope-old", "ScopePremise", "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "scope-flip", "scope-flip", "ScopePremise", "lives_in", "Berlin",
        "single", "2026-01-02", "2026-01-02");
    imp(&mut store, entry("scope-restore", "a", "alpha", "2026-01-03"), "ScopePremise lives in Paris.");
    let (pid, text) = passage(&store, "scope-restore");
    let mut restore = spec_full("scope-restore", "ScopePremise", "lives_in", "Paris", "single", "2026-01-03",
        vec![support(&pid, &text, "ScopePremise lives in Paris")]);
    restore.scope = "staging".into();
    upsert_fact(&mut store, &restore).unwrap();
    let dependent = write_grounded(&mut store, "scope-dependent", "scope-dependent", "ScopeDependent",
        "will_visit", "Paris", "multi", "2026-01-01", "2026-01-01");
    edge(&mut store, &dependent, &old, "depends_on");
    for (scope, expected) in [("", "stale_dependency"), ("prod", "stale_dependency"), ("staging", "active")] {
        assert_scoped_consumers(&store, &dependent, "ScopeDependent", scope, expected);
    }
}

/// C2/C5 verification matrix: unified effective-premise resolution with
/// scope-dominant singletons. A global premise overridden in the staging
/// read scope is never a direct premise there — it is superseded, restored
/// through a same-value carrier, or dead, and every consumer surface
/// (search, profile, explain) must agree on exactly one outcome per read
/// scope. Production reads never see the staging override at all.
#[test]
fn scoped_singleton_premise_resolution_matrix() {
    // Scenario construction: global singleton premise `Paris` (hq_city),
    // one global dependent whose truth relies on it, plus a scenario-specific
    // staging-scope override arrangement. All writes share valid_from
    // 2026-01-01 so scope specificity is the dominance tiebreaker — the
    // exact condition under which a scoped override ejects a global row.
    let setup = |variant: &str| -> (tempfile::TempDir, Store, String) {
        let (dir, mut store) = test_store();
        let premise = write_grounded(&mut store, "c2-p", "c2-p", "C2Co", "hq_city", "Paris",
            "single", "2026-01-01", "2026-01-01");
        let dependent = write_grounded(&mut store, "c2-d", "c2-d", "C2Co", "expansion", "expand europe",
            "single", "2026-01-01", "2026-01-01");
        edge(&mut store, &dependent, &premise, "depends_on");
        match variant {
            "base" => {}
            "berlin" => {
                write_grounded_scoped(&mut store, "c2-sb", "c2-sb", "C2Co", "hq_city", "Berlin",
                    "single", "2026-01-01", "2026-01-01", "staging");
            }
            "paris-healthy" => {
                write_grounded_scoped(&mut store, "c2-sp", "c2-sp", "C2Co", "hq_city", "Paris",
                    "single", "2026-01-01", "2026-01-01", "staging");
            }
            "paris-dead" => {
                let q = write_grounded_scoped(&mut store, "c2-q", "c2-q", "C2Co", "zoning", "industrial",
                    "single", "2026-01-01", "2026-01-01", "staging");
                let staging_paris = write_grounded_scoped(&mut store, "c2-sp", "c2-sp", "C2Co", "hq_city", "Paris",
                    "single", "2026-01-01", "2026-01-01", "staging");
                edge(&mut store, &staging_paris, &q, "depends_on");
                revoke(&store, "c2-q", "alpha").unwrap();
            }
            "revoked-berlin" => {
                write_grounded_scoped(&mut store, "c2-sb", "c2-sb", "C2Co", "hq_city", "Berlin",
                    "single", "2026-01-01", "2026-01-01", "staging");
                revoke(&store, "c2-sb", "alpha").unwrap();
            }
            "conflict" => {
                write_grounded_scoped(&mut store, "c2-sb", "c2-sb", "C2Co", "hq_city", "Berlin",
                    "single", "2026-01-01", "2026-01-01", "staging");
                write_grounded_scoped(&mut store, "c2-sr", "c2-sr", "C2Co", "hq_city", "Rome",
                    "single", "2026-01-01", "2026-01-01", "staging");
            }
            _ => unreachable!(),
        }
        (dir, store, dependent)
    };

    let scenarios: &[(&str, &str, &str)] = &[
        // (variant, prod expectation, staging expectation)
        ("base", "active", "active"),
        ("berlin", "active", "stale_dependency"),
        ("paris-healthy", "active", "active"),
        ("paris-dead", "active", "needs_recheck"),
        ("revoked-berlin", "active", "active"),
        ("conflict", "active", "stale_dependency"),
    ];
    for (variant, prod, staging) in scenarios {
        let (_dir, store, dependent) = setup(variant);
        for (scope, expected) in [("prod", *prod), ("staging", *staging)] {
            assert_scoped_consumers(&store, &dependent, "C2Co", scope, expected);
        }
        // The unscoped read is scope-blind: the global premise is the
        // dominant winner of its own unscoped slot, so the dependent is
        // plain active truth there regardless of any staging arrangement.
        assert_scoped_consumers(&store, &dependent, "C2Co", "", "active");
    }
}

/// C1 end-to-end propagation: truncation uncertainty in a restoration
/// winner's own dependency past flows through the winner into the restored
/// dependent, across correction edges to the correction target, and
/// symmetrically across contradictions — over a dependency ring, without
/// ever touching an independent component. Every degraded node surfaces
/// `needs_recheck`, NEVER active.
#[test]
fn restoration_uncertainty_propagates_through_corrections() {
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("rup-batch", "a", "alpha", "2026-01-01"), "Batch uncertainty evidence.");
    let (pid, ptext) = passage(&store, "rup-batch");

    // Restoration slot: Paris Jan1 (premise), Berlin Jan2, Paris Jan3 (winner).
    let p1 = write_grounded(&mut store, "rup-p1", "rup-p1", "RupCity", "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "rup-p2", "rup-p2", "RupCity", "lives_in", "Berlin",
        "single", "2026-01-02", "2026-01-02");
    let p3 = write_grounded(&mut store, "rup-p3", "rup-p3", "RupCity", "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03");

    // P3 sits on a dependency ring with R and depends on a deep chain whose
    // tail truncates out of the closure.
    let ring = batch_fact(&mut store, &pid, &ptext, "rup-ring", "RupRing", "ring mate");
    edge(&mut store, &p3, &ring, "depends_on");
    edge(&mut store, &ring, &p3, "depends_on");
    let mut prev = p3.clone();
    let mut chain_ids = Vec::new();
    for i in 0..9 {
        let name = format!("RupChain{i}");
        let node = batch_fact(&mut store, &pid, &ptext, &format!("rup-x{i}"), &name, "deep foundation");
        edge(&mut store, &prev, &node, "depends_on");
        chain_ids.push(node.clone());
        prev = node;
    }

    // Correction chain: C1 corrects C2 corrects T; C2 relies on the
    // superseded premise P1, restored through P3. X contradicts T.
    let t = batch_fact(&mut store, &pid, &ptext, "rup-t", "RupTarget", "contested claim");
    let c1 = batch_fact(&mut store, &pid, &ptext, "rup-c1", "RupC1", "first correction");
    let c2 = batch_fact(&mut store, &pid, &ptext, "rup-c2", "RupC2", "second correction");
    let x = batch_fact(&mut store, &pid, &ptext, "rup-x-peer", "RupPeer", "contradicting peer");
    edge(&mut store, &c1, &c2, "corrects");
    edge(&mut store, &c2, &t, "corrects");
    edge(&mut store, &c2, &p1, "depends_on");
    edge(&mut store, &t, &x, "contradicts");

    // Independent healthy component: must never be touched.
    let i2 = batch_fact(&mut store, &pid, &ptext, "rup-i2", "RupIndep2", "independent base");
    let i1 = batch_fact(&mut store, &pid, &ptext, "rup-i1", "RupIndep1", "independent dependent");
    edge(&mut store, &i1, &i2, "depends_on");

    let as_of = "2026-02-01";
    let explain_at = |id: &str| -> (String, crate::facts::truth::ResolutionCompleteness) {
        let (response, _c, completeness) = explain::explain_fact_counted(&store, &projects(), &explain::ExplainRequest {
            fact_id: Some(id.into()), subject: None, predicate: None, query: None,
            as_of: Some(as_of.into()), scope: None,
                include_metrics: false,
    }).unwrap();
        (response.belief_status.unwrap_or_else(|| "<none>".into()), completeness)
    };

    let (t_status, t_completeness) = explain_at(&t);
    assert_eq!(t_status, "needs_recheck", "correction target is fail-closed, never active");
    assert_eq!(t_completeness, crate::facts::truth::ResolutionCompleteness::DepthExceeded,
        "the truncation is observable end-to-end");
    assert_eq!(explain_at(&c2).0, "needs_recheck", "restored dependent degrades through the winner");
    assert_eq!(explain_at(&x).0, "needs_recheck", "contradiction peer is uncertain symmetrically");
    assert_eq!(explain_at(&ring).0, "needs_recheck", "ring mate degrades through the cycle exactly once");
    // C1's own truth is intact: uncertainty of its correction TARGET never
    // flows backwards into the corrector.
    assert_eq!(explain_at(&c1).0, "active", "upstream corrector stays healthy");
    assert_eq!(explain_at(&i1).0, "active", "independent component unaffected");
    assert_eq!(explain_at(&i2).0, "active", "independent component unaffected");
}

/// C1 multi-winner restoration: when a superseded premise's value is carried
/// by TWO tied same-value winners, one conclusively healthy carrier is enough
/// — the dependent stays active and correction exact. But when every
/// conclusive carrier is dead and the only remaining carriers are uncertain,
/// the dependent itself is unverifiable: it degrades fail-closed and the
/// correction target becomes `needs_recheck`, NEVER the active answer an
/// inert-corrector evaluation would resurrect.
///
/// The tied winners are constructed through case-variant scopes: `staging`
/// and `STAGING` are distinct durable claim slots (so neither write folds
/// into the other and each row wins its own timeline), while scoped reads
/// match scopes case-insensitively — both rows are visible, both carry the
/// exact-scope dominance override at equal valid time and authority, so
/// they tie as logical-slot winners in the `staging` read. Winner W_b's
/// premises sit behind a hub wide enough to overflow the closure row budget
/// (targeted reads truncate, W_b is uncertain) yet narrow enough that the
/// full-table per-root dependency budget still evaluates exactly.
#[test]
fn multi_winner_restoration_preserves_healthy_winner_and_degrades_when_none_survive() {
    // variant a: one healthy winner + one truncated winner.
    // variant b: one revoked-premise dead winner + one truncated winner.
    for variant in ["a", "b"] {
        let (_dir, mut store) = test_store();
        imp(&mut store, entry("mw-batch", "a", "alpha", "2026-01-01"), "Batch multi-winner evidence.");
        let (pid, ptext) = passage(&store, "mw-batch");

        // The superseded premise chain in the global slot: Paris Jan1,
        // Berlin Jan2 — the Paris value then returns ONLY through the two
        // tied scoped winners at Jan 3.
        let p1 = write_grounded(&mut store, "mw-p1", "mw-p1", "MwCity", "lives_in", "Paris",
            "single", "2026-01-01", "2026-01-01");
        write_grounded(&mut store, "mw-p2", "mw-p2", "MwCity", "lives_in", "Berlin",
            "single", "2026-01-02", "2026-01-02");
        let wa = write_grounded_scoped(&mut store, "mw-wa", "mw-wa", "MwCity", "lives_in", "Paris",
            "single", "2026-01-03", "2026-01-03", "staging");
        let wb = write_grounded_scoped(&mut store, "mw-wb", "mw-wb", "MwCity", "lives_in", "Paris",
            "single", "2026-01-03", "2026-01-03", "STAGING");

        // Dependent relies on the superseded global Paris premise; the
        // dependent corrects the target.
        let t = batch_fact(&mut store, &pid, &ptext, "mw-t", "MwTarget", "contested claim");
        let c = batch_fact(&mut store, &pid, &ptext, "mw-c", "MwCorrector", "correction");
        edge(&mut store, &c, &p1, "depends_on");
        edge(&mut store, &c, &t, "corrects");

        // Winner W_b depends on one hub that fans out to 250 leaf premises:
        // deep enough in ROWS to overflow the targeted closure budget (T+C+
        // slot rows+hub+Q exceed 256 together with the leaf frontier) while
        // the full-table per-root traversal stays inside its own budget, so
        // the truncation — and with it W_b's uncertainty — is specific to
        // closure-narrowed reads.
        let hub = batch_fact(&mut store, &pid, &ptext, "mw-hub", "MwHub", "hub foundation");
        edge(&mut store, &wb, &hub, "depends_on");
        for i in 0..250 {
            let name = format!("MwLeaf{i}");
            let leaf = batch_fact(&mut store, &pid, &ptext, &format!("mw-x{i}"), &name, "leaf foundation");
            edge(&mut store, &hub, &leaf, "depends_on");
        }
        if variant == "b" {
            // Winner W_a is conclusively dead: its only premise's evidence
            // is revoked — degraded exactly, never uncertain. The premise
            // sits one depth hop CLOSER than the leaf frontier, so the
            // wholesale breadth rejection cannot sweep it into uncertainty.
            let q = write_grounded_scoped(&mut store, "mw-q", "mw-q", "MwCity", "zoning", "industrial",
                "single", "2026-01-01", "2026-01-01", "staging");
            edge(&mut store, &wa, &q, "depends_on");
            revoke(&store, "mw-q", "alpha").unwrap();
        }

        let as_of = "2026-02-01";
        let explain_at = |id: &str, scope: &str| -> String {
            explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
                fact_id: Some(id.into()), subject: None, predicate: None, query: None,
                as_of: Some(as_of.into()), scope: Some(scope.into()),
                    include_metrics: false,
    }).unwrap().belief_status.unwrap_or_else(|| "<none>".into())
        };
        if variant == "a" {
            // The conclusively healthy winner preserves the restoration:
            // the dependent stays active and the correction lands exactly.
            assert_eq!(explain_at(&c, "staging"), "active",
                "healthy carrier keeps the restored dependent active");
            assert_eq!(explain_at(&t, "staging"), "superseded",
                "correction exact despite the truncated twin winner");
        } else {
            // No conclusive carrier survives: the dependent is unverifiable
            // and the correction target is fail-closed — never active.
            assert_eq!(explain_at(&c, "staging"), "needs_recheck",
                "dead+uncertain carriers make the dependent unverifiable");
            assert_eq!(explain_at(&t, "staging"), "needs_recheck",
                "target degrades fail-closed, NEVER active");
        }
        // The full-table read is exact in both variants: winner W_b is
        // conclusively healthy there, so the correction lands — and the
        // truncated targeted read never disagrees in the unsafe direction.
        let rows = search_facts(&store, &projects(), "MwTarget", as_of, "staging", true, 50).unwrap();
        let hit = rows.facts.iter().find(|h| h.fact_id == t);
        assert!(hit.is_none_or(|h| h.status != "active"),
            "full-table search never shows the target active: {:?}", hit.map(|h| h.status.as_str()));
    }
}

/// C6: combined-graph deterministic differential reference test. One small
/// deterministic graph mixes every truth-maintenance feature at once —
/// singleton replacement and restoration, a scoped staging override,
/// depends_on, corrects, contradicts, a dependency cycle and evidence
/// revocation — and an explicit hand-derived reference table pins the exact
/// effective status of every fact in every read scope. All three consumer
/// surfaces (full-table search, targeted explain, targeted profiles) must
/// agree with the reference and with each other, and a second truncated
/// arrangement enforces the conservative safety invariant: closure-narrowed
/// reads never activate what complete evaluation suppresses.
#[test]
fn combined_reference_graph_equivalence() {
    let as_of = "2026-02-01";
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("cg-batch", "a", "alpha", "2026-01-01"), "Batch combined graph evidence.");
    let (pid, ptext) = passage(&store, "cg-batch");

    // Singleton replacement + restoration in the global city slot, with a
    // staging-scope override at exactly the restoration instant: in scoped
    // staging reads the staging Berlin row dominates the global Paris row
    // (equal valid time, scope specificity tiebreaks), so the restored value
    // is staging-local truth only.
    let p1 = write_grounded(&mut store, "cg-p1", "cg-p1", "CgCity", "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    let p2 = write_grounded(&mut store, "cg-p2", "cg-p2", "CgCity", "lives_in", "Berlin",
        "single", "2026-01-02", "2026-01-02");
    let p3 = write_grounded(&mut store, "cg-p3", "cg-p3", "CgCity", "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03");
    let sb = write_grounded_scoped(&mut store, "cg-sb", "cg-sb", "CgCity", "lives_in", "Berlin",
        "single", "2026-01-03", "2026-01-03", "staging");

    // Dependency chain: D relies on the superseded premise; corrector C
    // relies on D and corrects T.
    let d = batch_fact(&mut store, &pid, &ptext, "cg-d", "CgDep", "depends on city");
    let t = batch_fact(&mut store, &pid, &ptext, "cg-t", "CgTarget", "contested claim");
    let c = batch_fact(&mut store, &pid, &ptext, "cg-c", "CgCorr", "correction");
    edge(&mut store, &d, &p1, "depends_on");
    edge(&mut store, &c, &d, "depends_on");
    edge(&mut store, &c, &t, "corrects");

    // Healthy contradiction pair and healthy dependency cycle.
    let x = batch_fact(&mut store, &pid, &ptext, "cg-x", "CgX", "claim x");
    let y = batch_fact(&mut store, &pid, &ptext, "cg-y", "CgY", "claim y");
    edge(&mut store, &x, &y, "contradicts");
    let r1 = batch_fact(&mut store, &pid, &ptext, "cg-r1", "CgR1", "ring one");
    let r2 = batch_fact(&mut store, &pid, &ptext, "cg-r2", "CgR2", "ring two");
    edge(&mut store, &r1, &r2, "depends_on");
    edge(&mut store, &r2, &r1, "depends_on");

    // Evidence revocation: DQ's premise evidence is withdrawn.
    let q = write_grounded(&mut store, "cg-q", "cg-q", "CgQSubj", "zoning", "industrial",
        "single", "2026-01-01", "2026-01-01");
    let dq = batch_fact(&mut store, &pid, &ptext, "cg-dq", "CgDQ", "needs zoning");
    edge(&mut store, &dq, &q, "depends_on");
    revoke(&store, "cg-q", "alpha").unwrap();

    // The explicit reference table: hand-derived effective status per fact
    // per read scope. Scope sensitivity is exact: the staging override makes
    // the restored value unavailable there, cascading stale truth through D
    // into C, inerting the correction and leaving T active — while every
    // scope-independent component (contradiction, cycle, revocation) is
    // invariant across scopes.
    let table: Vec<(&String, &str, &str, &str, &str)> = vec![
        // (fact, subject query, "", "prod", "staging")
        (&p1, "CgCity", "superseded", "superseded", "superseded"),
        (&p2, "CgCity", "superseded", "superseded", "superseded"),
        (&p3, "CgCity", "active", "active", "scoped_overridden"),
        (&sb, "CgCity", "active", "<skip>", "active"),
        (&d, "CgDep", "active", "active", "stale_dependency"),
        (&c, "CgCorr", "active", "active", "stale_dependency"),
        (&t, "CgTarget", "superseded", "superseded", "active"),
        (&x, "CgX", "conflicted", "conflicted", "conflicted"),
        (&y, "CgY", "conflicted", "conflicted", "conflicted"),
        (&r1, "CgR1", "active", "active", "active"),
        (&r2, "CgR2", "active", "active", "active"),
        (&dq, "CgDQ", "needs_recheck", "needs_recheck", "needs_recheck"),
    ];
    for (fact, subject, unscoped, prod, staging) in &table {
        for (scope, expected) in [("", unscoped), ("prod", prod), ("staging", staging)] {
            if *expected == "<skip>" {
                continue;
            }
            // Targeted explain matches the reference exactly.
            let status = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
                fact_id: Some((*fact).clone()), subject: None, predicate: None, query: None,
                as_of: Some(as_of.into()), scope: Some((*scope).into()),
                    include_metrics: false,
    }).unwrap().belief_status.unwrap_or_else(|| "<none>".into());
            assert_eq!(&status, expected, "explain fact {fact} scope {scope:?}");
            // Full-table search agrees: superseded rows are collapsed out of
            // the row surface, everything else carries exactly the reference
            // status.
            let rows = search_facts(&store, &projects(), subject, as_of, scope, true, 80).unwrap();
            let hit = rows.facts.iter().find(|h| h.fact_id == **fact);
            if matches!(*expected, "superseded" | "scoped_overridden") {
                // Collapsed and scope-dominated rows are never visible
                // beliefs in this read, and certainly never active.
                assert!(hit.is_none_or(|h| h.status != "active"),
                    "search never activates suppressed fact {fact} in scope {scope:?}");
            } else if let Some(hit) = hit {
                assert_eq!(hit.status, *expected, "search fact {fact} scope {scope:?}");
            }
            // Targeted profiles agree through the presence contract: active
            // and inspectable degraded rows surface, collapsed or conflicted
            // rows never do.
            let prof = profile::build_entity_profiles(&store, &projects(), subject, as_of, scope, true, 80).unwrap();
            let present = prof.entity_profiles.iter().flat_map(|e| &e.categories)
                .flat_map(|cat| &cat.items).any(|item| item.fact_id == **fact);
            let expect_present = matches!(*expected, "active" | "needs_recheck" | "stale_dependency");
            assert_eq!(present, expect_present, "profile presence fact {fact} scope {scope:?}");
        }
    }

    // Conservative safety invariant on truncated graphs: a corrector whose
    // restoration chain carries an over-depth dependency tail is exact in
    // the full-table read (target superseded) while the closure-narrowed
    // targeted read degrades fail-closed — and NEVER activates the target
    // that complete evaluation suppresses.
    let (_d2, mut store2) = test_store();
    let (t2, _c2) = {
        imp(&mut store2, entry("cg2-batch", "a", "alpha", "2026-01-01"), "Batch truncation evidence.");
        let (pid2, ptext2) = passage(&store2, "cg2-batch");
        let t2 = batch_fact(&mut store2, &pid2, &ptext2, "cg2-t", "Cg2Target", "contested claim");
        let q1 = write_grounded(&mut store2, "cg2-p1", "cg2-p1", "Cg2City", "lives_in", "Paris",
            "single", "2026-01-01", "2026-01-01");
        write_grounded(&mut store2, "cg2-p2", "cg2-p2", "Cg2City", "lives_in", "Berlin",
            "single", "2026-01-02", "2026-01-02");
        let q3 = write_grounded(&mut store2, "cg2-p3", "cg2-p3", "Cg2City", "lives_in", "Paris",
            "single", "2026-01-03", "2026-01-03");
        let c2 = batch_fact(&mut store2, &pid2, &ptext2, "cg2-c", "Cg2Corr", "correction");
        edge(&mut store2, &c2, &q1, "depends_on");
        edge(&mut store2, &c2, &t2, "corrects");
        // Wide dependency fan-out off the restoration winner through one
        // hub: the leaf frontier overflows the closure row budget (targeted
        // reads truncate) while the full-table per-root dependency budget
        // still evaluates exactly — truncation-specific uncertainty.
        let hub2 = batch_fact(&mut store2, &pid2, &ptext2, "cg2-hub", "Cg2Hub", "hub foundation");
        edge(&mut store2, &q3, &hub2, "depends_on");
        for i in 0..251 {
            let name = format!("Cg2Leaf{i}");
            let leaf = batch_fact(&mut store2, &pid2, &ptext2, &format!("cg2-x{i}"), &name, "leaf foundation");
            edge(&mut store2, &hub2, &leaf, "depends_on");
        }
        (t2, c2)
    };
    // Complete evaluation: the full-table search view never activates the
    // corrected target.
    let full_rows = search_facts(&store2, &projects(), "Cg2Target", as_of, "", true, 50).unwrap();
    let full_hit = full_rows.facts.iter().find(|h| h.fact_id == t2);
    assert!(full_hit.is_none_or(|h| h.status != "active"), "complete evaluation never activates the target");
    // Truncated targeted reads degrade but NEVER activate it either: the
    // conservative invariant in both directions of the depth budget.
    for scope in ["", "prod", "staging"] {
        let status = explain::explain_fact(&store2, &projects(), &explain::ExplainRequest {
            fact_id: Some(t2.clone()), subject: None, predicate: None, query: None,
            as_of: Some(as_of.into()), scope: Some(scope.into()),
                include_metrics: false,
    }).unwrap().belief_status.unwrap_or_else(|| "<none>".into());
        assert_ne!(status, "active", "truncated read in scope {scope:?} never activates the target: {status}");
    }
}

// ---------------------------------------------------------------------------
// C6 generated-topology differential harness: an independent naive scoped
// reference evaluator plus a compact deterministic topology generator.
// ---------------------------------------------------------------------------

/// One generated fact. `day` is the valid_from day-of-month in January 2026;
/// the read as_of is February 1, after every generated write.
#[derive(Clone)]
struct GenFact {
    key: String,
    subject: String,
    predicate: String,
    object: String,
    scope: String,
    single: bool,
    day: u32,
    revoked: bool,
}

/// The truth-role a fact plays in its topology, used to vary WHERE the
/// truncation bomb lands: truncating a dependent exercises dependency-chain
/// uncertainty, truncating a restoration carrier exercises winner-layer
/// restoration analysis, truncating a scoped dominator exercises
/// dominance-layer ejection analysis, and truncating a corrector or
/// contradiction peer exercises effect-channel uncertainty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum TruncationSite {
    Dependent,
    RestorationCarrier,
    ScopedDominator,
    Corrector,
    ContradictionPeer,
}

/// One generated topology: facts, edges over fact indices, and the order
/// facts are written in (write-order permutation is a variation dimension —
/// within one temporal chain the relative day order is always preserved).
struct GenTopology {
    name: String,
    facts: Vec<GenFact>,
    edges: Vec<(usize, usize, &'static str)>,
    write_order: Vec<usize>,
    /// Every applicable (role, fact index) truncation site of this
    /// topology — the truncated variants bomb each representative role in
    /// turn, never one hardcoded target.
    truncation_sites: Vec<(TruncationSite, usize)>,
}

/// The independent naive reference: one expected readout status per fact
/// for one read scope. Statuses: active / superseded / conflicted /
/// needs_recheck / stale_dependency / scoped_overridden / gone (evidence
/// dead) / invisible (out of scope for this read).
fn reference_eval_scoped(facts: &[GenFact], edges: &[(usize, usize, &str)], scope: &str) -> Vec<&'static str> {
    let n = facts.len();
    let as_of = 20u32; // February read: every January write is in its past.
    let visible: Vec<bool> = facts.iter().map(|f| {
        scope.is_empty() || f.scope.is_empty() || f.scope.eq_ignore_ascii_case(scope)
    }).collect();
    let evidence_ok: Vec<bool> = facts.iter().map(|f| !f.revoked).collect();

    // Temporal projection per claim lane (subject, predicate, exact scope):
    // singleton writes supersede strictly-earlier writes in their own lane.
    // Lanes never interact temporally across scopes — scoped overriding is
    // a read-time dominance phenomenon, never a write-time supersession.
    let mut valid_until: Vec<Option<u32>> = vec![None; n];
    for i in 0..n {
        if !facts[i].single {
            continue;
        }
        for j in 0..n {
            // Evidence-dead rows never supersede: revocation erases the
            // claim as if never grounded, so the earlier alive row stands —
            // production read-time temporal projection agrees.
            if i != j && facts[j].single && evidence_ok[j]
                && facts[j].subject == facts[i].subject && facts[j].predicate == facts[i].predicate
                && facts[j].scope == facts[i].scope
                && facts[j].day > facts[i].day
            {
                valid_until[i] = Some(valid_until[i].map_or(facts[j].day, |u: u32| u.min(facts[j].day)));
            }
        }
    }
    let temporally_active: Vec<bool> = (0..n).map(|i| {
        if !facts[i].single {
            return true;
        }
        facts[i].day <= as_of && valid_until[i].is_none_or(|u| as_of < u)
    }).collect();
    let temporally_superseded: Vec<bool> = (0..n).map(|i| facts[i].single && !temporally_active[i]).collect();

    // Temporal conflict: same-lane same-latest-day different-value rows.
    let mut temporally_conflicted = vec![false; n];
    for i in 0..n {
        if !facts[i].single || !temporally_active[i] || !evidence_ok[i] {
            continue;
        }
        let lane: Vec<usize> = (0..n).filter(|&j| {
            facts[j].single && temporally_active[j] && evidence_ok[j]
                && facts[j].subject == facts[i].subject && facts[j].predicate == facts[i].predicate
                && facts[j].scope == facts[i].scope
        }).collect();
        let max_day = lane.iter().map(|&j| facts[j].day).max().unwrap();
        if facts[i].day != max_day {
            continue;
        }
        let top: Vec<usize> = lane.iter().copied().filter(|&j| facts[j].day == max_day).collect();
        let distinct: HashSet<&str> = top.iter().map(|&j| facts[j].object.as_str()).collect();
        if distinct.len() > 1 {
            temporally_conflicted[i] = true;
        }
    }

    let active_at = |i: usize| -> bool { visible[i] && evidence_ok[i] && temporally_active[i] };

    // Edge applicability per scope — mirrors production edge_applies_in_scope.
    let edge_applies = |kind: &str, from: usize, to: usize| -> bool {
        let (fs, ts) = (facts[from].scope.as_str(), facts[to].scope.as_str());
        if !scope.is_empty() {
            let vis = |s: &str| s.is_empty() || s.eq_ignore_ascii_case(scope);
            return vis(fs) && vis(ts);
        }
        let same_scope = fs.eq_ignore_ascii_case(ts);
        match kind {
            "corrects" => fs.is_empty() || same_scope,
            "contradicts" => same_scope,
            "depends_on" => ts.is_empty() || same_scope,
            _ => true,
        }
    };

    // Outer fixpoint over (corrected, contradicted): winners are recomputed
    // per round because correction ejects rows from the arrangement.
    let mut corrected: HashSet<usize> = HashSet::new();
    let mut contradicted: HashSet<usize> = HashSet::new();
    let mut quality = vec![0u8; n];
    let mut final_winners: Vec<bool> = vec![false; n];
    for _outer in 0..30 {
        // Winner arrangement over rows active in this round.
        let participates = |i: usize, corr: &HashSet<usize>| -> bool { active_at(i) && !corr.contains(&i) };
        // winners_of_slot: map fact -> is winner, recomputed per round.
        let compute_winners = |corr: &HashSet<usize>| -> Vec<bool> {
            let mut is_winner = vec![false; n];
            if scope.is_empty() {
                // Unscoped: every participating row wins its own lane —
                // lanes never interact without a read scope.
                for i in 0..n {
                    if facts[i].single && participates(i, corr) {
                        is_winner[i] = true;
                    }
                }
            } else {
                // Scoped: logical slot (subject, predicate) across visible
                // lanes, narrowed to the dominant rows by (day, authority,
                // scope exactness).
                for i in 0..n {
                    if !facts[i].single || !participates(i, corr) {
                        continue;
                    }
                    let slot: Vec<usize> = (0..n).filter(|&j| {
                        facts[j].single && participates(j, corr)
                            && facts[j].subject == facts[i].subject && facts[j].predicate == facts[i].predicate
                    }).collect();
                    let key = |j: usize| -> (u32, i64, i64) {
                        let exact = i64::from(!facts[j].scope.is_empty() && facts[j].scope.eq_ignore_ascii_case(scope));
                        (facts[j].day, 0, exact)
                    };
                    let best = slot.iter().map(|&j| key(j)).max().unwrap();
                    for &j in &slot {
                        if key(j) == best {
                            is_winner[j] = true;
                        }
                    }
                }
            }
            is_winner
        };
        let winners = compute_winners(&corrected);
        final_winners = winners.clone();
        let conflicted_premise: Vec<bool> = (0..n)
            .map(|i| temporally_conflicted[i] || contradicted.contains(&i))
            .collect();

        // Slot membership mirroring production slot keys: unscoped reads
        // group winners per exact claim lane (subject, predicate, scope);
        // scoped reads merge every visible lane into the logical slot.
        let same_slot = |j: usize, to: usize| -> bool {
            facts[j].subject == facts[to].subject && facts[j].predicate == facts[to].predicate
                && (!scope.is_empty() || facts[j].scope == facts[to].scope)
        };

        // Premise resolution mirroring production resolve_premise over the
        // round arrangement.
        let resolve = |to: usize, winners: &[bool]| -> u8 {
            // 0 direct-participating, 1 superseded, 2 unavailable, 3 restored
            if !visible[to] {
                return 2;
            }
            if !facts[to].single {
                return if active_at(to) && !corrected.contains(&to) { 0 } else { 2 };
            }
            if active_at(to) && !corrected.contains(&to) && winners[to] {
                return 0;
            }
            let slot_has_winners = (0..n).any(|j| winners[j] && same_slot(j, to));
            // Restoration: same-value winners of to's slot (excluding to).
            let same_value_exists = (0..n).any(|j| {
                j != to && winners[j] && same_slot(j, to) && facts[j].object == facts[to].object
            });
            if same_value_exists {
                3
            } else if slot_has_winners {
                1
            } else {
                2
            }
        };

        // Dependency quality — greatest-fixpoint iteration from all-active.
        quality = vec![0u8; n];
        loop {
            let mut next_q = quality.clone();
            for (f, cell) in next_q.iter_mut().enumerate() {
                if !active_at(f) || corrected.contains(&f) {
                    continue;
                }
                let mut worst = 0u8;
                for &(from, to, kind) in edges.iter().filter(|e| e.2 == "depends_on") {
                    if from != f || to == f || !edge_applies(kind, from, to) {
                        continue;
                    }
                    let resolution = resolve(to, &winners);
                    let contribution = match resolution {
                        0 => if conflicted_premise[to] { 2 } else { quality[to] },
                        3 => {
                            // Best-of across same-value winners of to's slot.
                            let best = (0..n)
                                .filter(|&w| w != to && winners[w] && same_slot(w, to)
                                    && facts[w].object == facts[to].object)
                                .map(|w| if conflicted_premise[w] { 2u8 } else { quality[w] })
                                .min();
                            best.unwrap_or(1)
                        }
                        1 => 1,
                        _ => 2,
                    };
                    worst = worst.max(contribution);
                }
                *cell = worst;
            }
            if next_q == quality {
                break;
            }
            quality = next_q;
        }

        // Correction suppression — synchronized least fixpoint over healthy
        // endpoints, mutual-correction peers conflict instead of suppressing.
        let healthy = |i: usize| active_at(i) && !temporally_conflicted[i] && quality[i] == 0;
        let corrects_pairs: Vec<(usize, usize)> = edges.iter()
            .filter(|e| e.2 == "corrects")
            .map(|e| (e.0, e.1))
            .filter(|&(c, t)| edge_applies("corrects", c, t) && healthy(c) && healthy(t))
            .collect();
        let reach = |start: usize, goal: usize| -> bool {
            let mut seen = HashSet::new();
            let mut stack = vec![start];
            while let Some(node) = stack.pop() {
                if node == goal {
                    return true;
                }
                if !seen.insert(node) {
                    continue;
                }
                for &(c, t) in &corrects_pairs {
                    if c == node {
                        stack.push(t);
                    }
                }
            }
            false
        };
        let mut suppressed: HashSet<usize> = HashSet::new();
        for _round in 0..(2 * n + 4) {
            let mut next_sup = suppressed.clone();
            for &(c, t) in &corrects_pairs {
                if c == t || suppressed.contains(&c) {
                    continue;
                }
                if reach(t, c) && reach(c, t) {
                    continue;
                }
                next_sup.insert(t);
            }
            if next_sup == suppressed {
                break;
            }
            suppressed = next_sup;
        }

        // Contradicted surface: explicit contradicts edges plus effective
        // mutual-correction cycles, endpoints effectively active.
        let effectively_active = |i: usize, sup: &HashSet<usize>| active_at(i) && !sup.contains(&i) && quality[i] == 0;
        let mut round_contradicted: HashSet<usize> = HashSet::new();
        for &(from, to, _) in edges.iter().filter(|e| e.2 == "contradicts") {
            if edge_applies("contradicts", from, to) && effectively_active(from, &suppressed) && effectively_active(to, &suppressed) {
                round_contradicted.insert(from);
                round_contradicted.insert(to);
            }
        }
        for i in 0..n {
            for j in 0..n {
                if i >= j || !effectively_active(i, &suppressed) || !effectively_active(j, &suppressed) {
                    continue;
                }
                let ea_reach = |start: usize, goal: usize| -> bool {
                    let mut seen = HashSet::new();
                    let mut stack = vec![start];
                    while let Some(node) = stack.pop() {
                        if node == goal {
                            return true;
                        }
                        if !seen.insert(node) {
                            continue;
                        }
                        for &(c, t) in &corrects_pairs {
                            if c == node && effectively_active(t, &suppressed) {
                                stack.push(t);
                            }
                        }
                    }
                    false
                };
                if ea_reach(i, j) && ea_reach(j, i) {
                    round_contradicted.insert(i);
                    round_contradicted.insert(j);
                }
            }
        }

        let new_corrected: HashSet<usize> = suppressed;
        if new_corrected == corrected && round_contradicted == contradicted {
            break;
        }
        corrected = new_corrected;
        contradicted = round_contradicted;
    }

    (0..n).map(|i| {
        if !evidence_ok[i] {
            "gone"
        } else if !visible[i] {
            "invisible"
        } else if corrected.contains(&i) || temporally_superseded[i] {
            "superseded"
        } else if quality[i] == 2 {
            "needs_recheck"
        } else if quality[i] == 1 {
            "stale_dependency"
        } else if temporally_conflicted[i] || contradicted.contains(&i) {
            "conflicted"
        } else if facts[i].single && active_at(i) && !final_winners[i] {
            "scoped_overridden"
        } else {
            "active"
        }
    }).collect()
}

/// Deterministic topology generator: 14 distinct small combined graphs
/// mixing singleton timelines (restoration chains, simple replacement,
/// same-day conflicts), scoped overrides (healthy, same-value, revoked,
/// conflicted), depends_on, corrects, contradicts, cycles, evidence
/// revocation and both component write orders. Every topology shares one
/// city logical slot so the scoped interactions compose with the graph
/// edges instead of sitting in isolation.
fn gen_topologies() -> Vec<GenTopology> {
    let mut out = Vec::new();
    // (name, timeline, override, composition, independent_revocation, reversed)
    let table: &[(&str, u8, u8, u8, bool, bool)] = &[
        ("g01", 1, 0, 1, false, false),
        ("g02", 1, 1, 1, false, false),
        ("g03", 1, 2, 1, false, false),
        ("g04", 1, 3, 1, false, false),
        ("g05", 2, 1, 1, false, false),
        ("g06", 1, 4, 1, false, false),
        ("g07", 1, 1, 2, false, false),
        ("g08", 1, 1, 3, false, false),
        ("g09", 3, 1, 4, false, false),
        ("g10", 1, 1, 5, false, false),
        ("g11", 1, 1, 1, true, false),
        ("g12", 4, 0, 1, false, false),
        ("g13", 1, 2, 2, false, true),
        ("g14", 2, 0, 3, true, true),
        // E1: historical restoration hidden by a scoped override.
        ("g15", 1, 1, 1, false, true),
        // E2: corrected scoped override exposing the restoration layer.
        ("g16", 1, 5, 6, false, false),
        // F7: unhealthy restoration carriers — revoked, stale, conflicted —
        // and a restoration-created dependency cycle.
        ("g17", 5, 0, 1, false, false),
        ("g18", 1, 0, 7, false, false),
        ("g19", 1, 0, 8, false, false),
        ("g20", 1, 0, 9, false, false),
    ];
    for (name, timeline, overrid, composition, independent_revocation, reversed) in table {
        let city = format!("{name}City");
        let mut facts: Vec<GenFact> = Vec::new();
        let mut chain_indices: Vec<usize> = Vec::new();
        let push = |key: String, subject: String, predicate: &str, object: &str, scope: &str, single: bool, day: u32, revoked: bool, facts: &mut Vec<GenFact>| -> usize {
            facts.push(GenFact {
                key, subject, predicate: predicate.into(), object: object.into(),
                scope: scope.into(), single, day, revoked,
            });
            facts.len() - 1
        };
        // Timeline in the global city lane.
        let timeline_rows: &[(&str, u32)] = match timeline {
            1 | 5 => &[("Paris", 1), ("Berlin", 2), ("Paris", 3)],
            2 => &[("Paris", 1), ("Berlin", 2)],
            3 => &[("Paris", 1)],
            _ => &[("Paris", 2), ("Berlin", 2)],
        };
        for (object, day) in timeline_rows {
            let idx = push(format!("{name}-city-{object}-{day}"), city.clone(), "lives_in", object, "", true, *day, false, &mut facts);
            chain_indices.push(idx);
        }
        // Timeline 5: the restoring carrier's evidence is genuinely revoked
        // — the unhealthiest carrier flavor, conclusively dead everywhere.
        if *timeline == 5 {
            facts[chain_indices[2]].revoked = true;
        }
        let p1 = chain_indices[0];
        // The restoration carrier: the final same-value row of a restoring
        // timeline — truncating it exercises the winner-layer analysis.
        let restoration_carrier = matches!(*timeline, 1 | 5).then(|| chain_indices[2]);
        // Scoped staging overrides in the same logical slot.
        let mut scoped_dominator: Option<usize> = None;
        match overrid {
            1 => {
                scoped_dominator = Some(push(format!("{name}-sb"), city.clone(), "lives_in", "Berlin", "staging", true, 3, false, &mut facts));
            }
            2 => {
                scoped_dominator = Some(push(format!("{name}-sp"), city.clone(), "lives_in", "Paris", "staging", true, 3, false, &mut facts));
            }
            3 => {
                scoped_dominator = Some(push(format!("{name}-sb"), city.clone(), "lives_in", "Berlin", "staging", true, 3, true, &mut facts));
            }
            4 => {
                scoped_dominator = Some(push(format!("{name}-sb"), city.clone(), "lives_in", "Berlin", "staging", true, 3, false, &mut facts));
                push(format!("{name}-sr"), city.clone(), "lives_in", "Rome", "staging", true, 3, false, &mut facts);
            }
            5 => {
                // E2 shape: the dominator exists and the composition phase
                // adds a corrector suppressing it, exposing the lower
                // restoration layer.
                scoped_dominator = Some(push(format!("{name}-sb"), city.clone(), "lives_in", "Berlin", "staging", true, 3, false, &mut facts));
            }
            _ => {}
        }
        // Graph composition over batch facts.
        let subject = |tag: &str| format!("{name}{tag}");
        let d = push(format!("{name}-d"), subject("Dep"), "chainrel", &format!("{name} depval"), "", false, 1, false, &mut facts);
        let mut edges: Vec<(usize, usize, &'static str)> = vec![(d, p1, "depends_on")];
        let mut component_indices: Vec<usize> = vec![d];
        let mut corrector_idx: Option<usize> = None;
        let mut contradiction_peer: Option<usize> = None;
        match composition {
            1 => {
                let t = push(format!("{name}-t"), subject("Target"), "chainrel", &format!("{name} targetval"), "", false, 1, false, &mut facts);
                let c = push(format!("{name}-c"), subject("Corr"), "chainrel", &format!("{name} corrval"), "", false, 1, false, &mut facts);
                edges.push((c, d, "depends_on"));
                edges.push((c, t, "corrects"));
                component_indices.extend([t, c]);
                corrector_idx = Some(c);
            }
            2 => {
                let x = push(format!("{name}-x"), subject("X"), "chainrel", &format!("{name} xval"), "", false, 1, false, &mut facts);
                edges.push((x, d, "contradicts"));
                component_indices.push(x);
                contradiction_peer = Some(x);
            }
            3 => {
                let r1 = push(format!("{name}-r1"), subject("R1"), "chainrel", &format!("{name} r1val"), "", false, 1, false, &mut facts);
                let r2 = push(format!("{name}-r2"), subject("R2"), "chainrel", &format!("{name} r2val"), "", false, 1, false, &mut facts);
                edges.push((r1, r2, "depends_on"));
                edges.push((r2, r1, "depends_on"));
                component_indices.extend([r1, r2]);
            }
            5 => {
                let m1 = push(format!("{name}-m1"), subject("M1"), "chainrel", &format!("{name} m1val"), "", false, 1, false, &mut facts);
                let m2 = push(format!("{name}-m2"), subject("M2"), "chainrel", &format!("{name} m2val"), "", false, 1, false, &mut facts);
                edges.push((m1, m2, "corrects"));
                edges.push((m2, m1, "corrects"));
                component_indices.extend([m1, m2]);
            }
            6 => {
                // E2 mechanics: a healthy corrector suppresses the scoped
                // dominator itself, exposing whatever restoration layer sits
                // underneath it in the staging read.
                if let Some(dominator) = scoped_dominator {
                    let oc = push(format!("{name}-oc"), subject("OCorr"), "chainrel", &format!("{name} ocorrval"), "", false, 1, false, &mut facts);
                    edges.push((oc, dominator, "corrects"));
                    component_indices.push(oc);
                    corrector_idx = Some(oc);
                }
            }
            7 => {
                // Stale restoration carrier: the carrier depends on a
                // premise conclusively superseded in its own zoning lane —
                // degraded exactly in complete evaluation, never uncertain.
                let q1 = push(format!("{name}-sq1"), subject("StaleZoning"), "zoning", "industrial", "", true, 1, false, &mut facts);
                push(format!("{name}-sq2"), subject("StaleZoning"), "zoning", "commercial", "", true, 2, false, &mut facts);
                if let Some(carrier) = restoration_carrier {
                    edges.push((carrier, q1, "depends_on"));
                    component_indices.push(carrier);
                }
                component_indices.push(q1);
            }
            8 => {
                // Conflicted restoration carrier: an effectively active peer
                // contradicts the carrier — the degradation rides the
                // restoration into the dependent.
                let x = push(format!("{name}-cx"), subject("ContraPeer"), "chainrel", &format!("{name} cxval"), "", false, 1, false, &mut facts);
                if let Some(carrier) = restoration_carrier {
                    edges.push((x, carrier, "contradicts"));
                }
                component_indices.push(x);
                contradiction_peer = Some(x);
            }
            9 => {
                // Restoration-created cycle: the carrier depends back on
                // the dependent, so the dependent's restoration edge and
                // the carrier's own premise close a genuine dependency
                // ring — eval_depends condenses it into a zero-cost SCC.
                if let Some(carrier) = restoration_carrier {
                    edges.push((carrier, d, "depends_on"));
                    component_indices.push(carrier);
                }
            }
            _ => {}
        }
        if *independent_revocation {
            let q = push(format!("{name}-q"), subject("Zoning"), "zoning", "industrial", "", true, 1, true, &mut facts);
            let dq = push(format!("{name}-dq"), subject("DQ"), "chainrel", &format!("{name} dqval"), "", false, 1, false, &mut facts);
            edges.push((dq, q, "depends_on"));
            component_indices.extend([q, dq]);
        }
        // Write order: chain lane writes stay day-ordered within the lane;
        // the reversed dimension flips whether graph components are written
        // before or after the chain.
        let non_chain: Vec<usize> = (0..facts.len()).filter(|i| !chain_indices.contains(i)).collect();
        let write_order: Vec<usize> = if *reversed {
            non_chain.iter().chain(chain_indices.iter()).copied().collect()
        } else {
            chain_indices.iter().chain(non_chain.iter()).copied().collect()
        };
        let mut truncation_sites: Vec<(TruncationSite, usize)> = vec![(TruncationSite::Dependent, d)];
        if let Some(carrier) = restoration_carrier {
            truncation_sites.push((TruncationSite::RestorationCarrier, carrier));
        }
        if let Some(dominator) = scoped_dominator {
            truncation_sites.push((TruncationSite::ScopedDominator, dominator));
        }
        if let Some(c) = corrector_idx {
            truncation_sites.push((TruncationSite::Corrector, c));
        }
        if let Some(x) = contradiction_peer {
            truncation_sites.push((TruncationSite::ContradictionPeer, x));
        }
        out.push(GenTopology {
            name: (*name).into(),
            facts,
            edges,
            write_order,
            truncation_sites,
        });
    }
    out
}

/// Write one topology into a fresh store, honoring the write-order
/// permutation; revoked facts go into dedicated revisions so the revocation
/// is genuine. Returns fact ids parallel to `topology.facts`.
fn write_topology(store: &mut Store, topology: &GenTopology) -> Vec<String> {
    imp(store, entry(&format!("{}-batch", topology.name), "a", "alpha", "2026-01-01"),
        "Batch generated topology notes. Batch generated topology notes.");
    let (pid, ptext) = passage(store, &format!("{}-batch", topology.name));
    let mut fact_ids: Vec<String> = vec![String::new(); topology.facts.len()];
    let mut revoke_revisions: Vec<String> = Vec::new();
    for &i in &topology.write_order {
        let fact = &topology.facts[i];
        let mut spec = if fact.revoked {
            let rev = format!("{}-rev{}", topology.name, i);
            let text = format!("{} {}.", fact.subject, fact.object);
            imp(store, entry(&rev, "a", "alpha", "2026-01-01"), &text);
            let (rpid, rptext) = passage(store, &rev);
            let needle = format!("{} {}", fact.subject, fact.object);
            revoke_revisions.push(rev);
            spec_full(&fact.key, &fact.subject, &fact.predicate, &fact.object,
                if fact.single { "single" } else { "multi" }, &day_iso(fact.day),
                vec![support(&rpid, &rptext, &needle)])
        } else {
            spec_full(&fact.key, &fact.subject, &fact.predicate, &fact.object,
                if fact.single { "single" } else { "multi" }, &day_iso(fact.day),
                vec![support(&pid, &ptext, "Batch")])
        };
        spec.scope = fact.scope.clone();
        fact_ids[i] = upsert_fact(store, &spec).unwrap().fact_id;
    }
    for &(from, to, kind) in &topology.edges {
        edge(store, &fact_ids[from], &fact_ids[to], kind);
    }
    for rev in &revoke_revisions {
        revoke(store, rev, "alpha").unwrap();
    }
    fact_ids
}

/// Assert one surface triplet (search, explain, profile presence) against
/// the reference statuses for one read scope.
fn assert_topology_surfaces(store: &Store, topology: &GenTopology, fact_ids: &[String], scope: &str, expected: &[&str]) {
    let as_of = "2026-02-01";
    for (i, fact) in topology.facts.iter().enumerate() {
        match expected[i] {
            "gone" => continue, // evidence-dead rows carry no row-level surface contract
            "invisible" => {
                let rows = search_facts(store, &projects(), &fact.object, as_of, scope, true, 50).unwrap();
                assert!(!rows.facts.iter().any(|h| h.fact_id == fact_ids[i]),
                    "topology {} fact {} invisible in scope {scope:?} must never surface in search", topology.name, i);
                continue;
            }
            _ => {}
        }
        // Search: collapsed (superseded) and scope-dominated rows are not
        // visible beliefs; everything else surfaces with exactly the
        // reference status.
        let rows = search_facts(store, &projects(), &fact.object, as_of, scope, true, 50).unwrap();
        let hit = rows.facts.iter().find(|h| h.fact_id == fact_ids[i]);
        if matches!(expected[i], "superseded" | "scoped_overridden") {
            assert!(hit.is_none_or(|h| h.status != "active"),
                "topology {} fact {} scope {scope:?}: search never activates a suppressed row (got {:?})",
                topology.name, i, hit.map(|h| h.status.as_str()));
        } else {
            assert_eq!(hit.map(|h| h.status.as_str()), Some(expected[i]),
                "topology {} fact {} ({}) search diverges in scope {scope:?}",
                topology.name, i, fact.object);
        }
        // Explain: exact status match.
        let explain = explain::explain_fact(store, &projects(), &explain::ExplainRequest {
            fact_id: Some(fact_ids[i].clone()), subject: None, predicate: None, query: None,
            as_of: Some(as_of.into()), scope: Some(scope.into()),
                include_metrics: false,
    }).unwrap().belief_status.unwrap_or_else(|| "<none>".into());
        assert_eq!(explain, expected[i],
            "topology {} fact {} ({}) explain diverges in scope {scope:?}",
            topology.name, i, fact.object);
        // Profile parity, exact in both directions at the level the profile
        // surface actually represents. Profiles deduplicate same-value rows
        // of one logical slot into one canonical representative (latest
        // valid time wins the merge), so row-exact presence is only
        // meaningful negatively: a suppressed row id NEVER surfaces as a
        // profile item, no matter which twin carries the memory. In the
        // positive direction the memory itself must be present: a belief
        // the reference calls active or inspectably degraded always has its
        // (predicate, object) memory in the subject's profile — merging can
        // change WHICH row represents it, never WHETHER it appears.
        let prof = profile::build_entity_profiles(store, &projects(), &fact.subject, as_of, scope, true, 80).unwrap();
        let items: Vec<&crate::facts::profile::EntityProfileItem> = prof.entity_profiles.iter()
            .flat_map(|e| e.categories.iter())
            .flat_map(|c| c.items.iter())
            .collect();
        if matches!(expected[i], "active" | "needs_recheck" | "stale_dependency") {
            let memory_present = items.iter().any(|item| item.predicate == fact.predicate && item.object == fact.object);
            assert!(memory_present,
                "topology {} fact {} ({}) memory missing from profile in scope {scope:?} (reference {})",
                topology.name, i, fact.object, expected[i]);
        } else {
            assert!(!items.iter().any(|item| item.fact_id == fact_ids[i]),
                "topology {} fact {} ({}) suppressed row surfaced in profile in scope {scope:?} (reference {})",
                topology.name, i, fact.object, expected[i]);
        }
    }
}

/// C6 multi-topology differential equivalence: every generated topology is
/// evaluated independently by the naive reference evaluator and through the
/// real durable pipeline, and all three consumer surfaces must agree with
/// the reference and with each other across the unscoped, prod and staging
/// reads. Truncated variants enforce the conservative safety invariant:
/// closure-narrowed targeted reads NEVER activate a fact that complete
/// evaluation suppresses.
#[test]
fn generated_small_graph_differential_equivalence() {
    let as_of = "2026-02-01";
    let topologies = gen_topologies();
    assert!(topologies.len() >= 12, "generator covers at least 12 distinct topologies");
    let mut status_tally: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for topology in &topologies {
        let (_dir, mut store) = test_store();
        let fact_ids = write_topology(&mut store, topology);
        for scope in ["", "prod", "staging"] {
            let expected = reference_eval_scoped(&topology.facts, &topology.edges, scope);
            for st in &expected {
                *status_tally.entry(format!("{st}@{scope:?}")).or_default() += 1;
            }
            assert_topology_surfaces(&store, topology, &fact_ids, scope, &expected);
        }

        // Truncated variants: bomb EVERY representative truncation role of
        // the topology in turn (deduplicated by role — one store build per
        // role). The bomb target's truth becomes unverifiable in
        // closure-narrowed reads through a slot-mate amplified leaf hub,
        // while complete evaluation is unaffected (healthy leaves change no
        // quality, and the reachable-node count stays far under the
        // evaluation budget). The oracle is the ACTUAL expanded graph:
        // full-table search_facts on the bombed store itself. Whenever
        // complete evaluation does not activate a fact, the truncated
        // targeted explain must NEVER return active and the default profile
        // must NEVER surface it.
        let mut bombed_roles: HashSet<TruncationSite> = HashSet::new();
        for &(site, bomb_idx) in &topology.truncation_sites {
            if !bombed_roles.insert(site) {
                continue;
            }
            let (_dir2, mut store2) = test_store();
            let fact_ids2 = write_topology(&mut store2, topology);
            imp(&mut store2, entry(&format!("{}-bomb-{}", topology.name, bomb_idx), "a", "alpha", "2026-01-01"),
                "Batch bomb notes. Batch bomb notes.");
            let (bpid, bptext) = passage(&store2, &format!("{}-bomb-{}", topology.name, bomb_idx));
            let hub = batch_fact(&mut store2, &bpid, &bptext, &format!("{}-hub-{}", topology.name, bomb_idx),
                &format!("{}Hub{}", topology.name, bomb_idx), "hub foundation");
            edge(&mut store2, &fact_ids2[bomb_idx], &hub, "depends_on");
            // Slot-mate amplified breadth bomb: every leaf slot carries 8
            // multi-cardinality rows, so a closure that reaches the leaf
            // frontier loads 8 rows per leaf (320 rows total — far over the
            // 256-row breadth cap), while the depends_on-reachable node
            // count stays tiny (40 leaves + hub). Complete full-table
            // evaluation is therefore genuinely unaffected — no budget
            // degradation contaminates the oracle — while closure-narrowed
            // targeted reads still truncate the frontier fail-closed.
            for i in 0..40 {
                let name = format!("{}BombLeaf{i}", topology.name);
                let mut first: Option<String> = None;
                for j in 0..8 {
                    let leaf = batch_fact(&mut store2, &bpid, &bptext, &format!("{}-bx{i}-{j}", topology.name),
                        &name, &format!("leaf foundation {i}/{j}"));
                    if j == 0 {
                        first = Some(leaf);
                    }
                }
                edge(&mut store2, &hub, &first.unwrap(), "depends_on");
            }
            for scope in ["", "prod", "staging"] {
                // F7 semantic ground truth: direct full-table resolve_truth
                // effective statuses of the ACTUAL expanded graph in this
                // scope — the complete-evaluation oracle every consumer
                // surface is compared against.
                let ground_truth = full_table_statuses_scoped(&store2, as_of, scope);
                for (i, fact) in topology.facts.iter().enumerate() {
                    // Complete evaluation of the ACTUAL expanded graph:
                    // full-table search on the bombed store, cross-checked
                    // against the resolve_truth ground truth. A fact counts
                    // as activated only when complete evaluation surfaces it
                    // active — collapsed, suppressed, degraded and invisible
                    // rows are all non-activated.
                    let rows = search_facts(&store2, &projects(), &fact.object, as_of, scope, true, 50).unwrap();
                    let search_status = rows.facts.iter().find(|h| h.fact_id == fact_ids2[i]).map(|h| h.status.as_str());
                    let truth_status = ground_truth.get(&fact_ids2[i]).map(String::as_str);
                    // Search is a projection over the same resolution: a
                    // row it surfaces must never carry a status DIRECTION
                    // the ground truth contradicts — search can only ever
                    // collapse truth-active rows, never invent activation.
                    if truth_status != Some("active") {
                        assert_ne!(search_status, Some("active"),
                            "topology {} fact {} scope {scope:?}: search activates what resolve_truth calls {truth_status:?}",
                            topology.name, i);
                    }
                    let complete_activated = rows.facts.iter().any(|h| h.fact_id == fact_ids2[i] && h.status == "active")
                        || truth_status == Some("active");
                    if complete_activated {
                        continue;
                    }
                    let explain = explain::explain_fact(&store2, &projects(), &explain::ExplainRequest {
                        fact_id: Some(fact_ids2[i].clone()), subject: None, predicate: None, query: None,
                        as_of: Some(as_of.into()), scope: Some(scope.into()),
                            include_metrics: false,
    }).unwrap().belief_status.unwrap_or_else(|| "<none>".into());
                    assert_ne!(explain, "active",
                        "topology {} site {:?} truncated explain in scope {scope:?} never activates non-activated fact {} ({})",
                        topology.name, site, i, fact.object);
                    let prof = profile::build_entity_profiles(&store2, &projects(), &fact.subject, as_of, scope, false, 80).unwrap();
                    let surfaced = prof.entity_profiles.iter()
                        .flat_map(|e| e.categories.iter())
                        .flat_map(|c| c.items.iter())
                        .any(|item| item.fact_id == fact_ids2[i]);
                    assert!(!surfaced,
                        "topology {} site {:?} truncated default profile in scope {scope:?} never surfaces non-activated fact {} ({})",
                        topology.name, site, i, fact.object);
                }
            }
        }
    }
    // Non-vacuity: the matrix must actually exercise the hard statuses, or
    // the differential comparison proves nothing.
    let tally_dump: Vec<_> = status_tally.iter().map(|(k, v)| format!("{k}={v}")).collect();
    for required in ["active", "superseded", "stale_dependency", "needs_recheck", "conflicted", "scoped_overridden", "gone", "invisible"] {
        assert!(status_tally.keys().any(|k| k.starts_with(required)),
            "reference matrix never exercises {required}: {tally_dump:?}");
    }
}

// ---------- F2 regression suite: restoration-created cycle depth-boundary parity ----------

/// Local counted-explain helper mirroring the scale-suite surface.
fn counted_explain(store: &Store, fact_id: &str) -> (explain::ExplainResponse, crate::facts::truth::ResolutionCounters, crate::facts::truth::ResolutionCompleteness) {
    explain::explain_fact_counted(store, &projects(), &explain::ExplainRequest {
        fact_id: Some(fact_id.into()), subject: None, predicate: None,
        query: None, as_of: Some("2026-01-15".into()), scope: None,
            include_metrics: false,
    }).unwrap()
}

fn graph_scoped_explain_status(store: &Store, fact_id: &str, as_of: &str, scope: &str) -> String {
    explain::explain_fact(store, &projects(), &explain::ExplainRequest {
        fact_id: Some(fact_id.into()), subject: None, predicate: None, query: None,
        as_of: Some(as_of.into()), scope: Some(scope.into()),
            include_metrics: false,
    }).unwrap().belief_status.unwrap_or_else(|| "<none>".into())
}


/// F2 fixture: a depends chain of `hops` multi-cardinality nodes into ring
/// head R, where R depends on the temporally superseded singleton premise
/// P1 (Paris, Jan 1). The Paris value is currently carried by P3 — the
/// alive unscoped tip of the same logical slot (P1 Paris Jan 1, P2 London
/// Jan 2 superseding it, P3 Paris Jan 3 superseding in turn) — and P3
/// depends back on R, closing a RESTORATION-created ring: eval_depends
/// routes R's premise through the effective restoration edge R -> P3, so
/// {R, P3} condense into one zero-cost SCC. The closure must measure the
/// same condensed depth — never charging the stored R -> P1 edge as an
/// extra hop once P1 materializes inside P3's slot. Returns (head, r, p1, p3).
fn restoration_ring_fixture(store: &mut Store, prefix: &str, hops: usize) -> (String, String, String, String) {
    imp(store, entry(&format!("{prefix}-ev"), "a", "alpha", "2026-01-01"), "Chain ring restoration evidence.");
    let (pid, ptext) = passage(store, &format!("{prefix}-ev"));
    // The singleton premise slot: P1 temporally superseded, P3 the alive
    // same-value carrier — the restoration arrangement.
    let p1 = write_grounded(store, &format!("{prefix}-p1"), &format!("{prefix}-p1"), &format!("{prefix}Prem"), "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(store, &format!("{prefix}-p2"), &format!("{prefix}-p2"), &format!("{prefix}Prem"), "lives_in", "London",
        "single", "2026-01-02", "2026-01-02");
    let p3 = write_grounded(store, &format!("{prefix}-p3"), &format!("{prefix}-p3"), &format!("{prefix}Prem"), "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03");
    // The chain: nodes 0..hops, head at index 0 — depends chain downward
    // into ring head R at condensed depth exactly `hops`.
    let mut ids = Vec::new();
    for i in 0..hops {
        let sp = support(&pid, &ptext, "Chain");
        let f = spec_full(&format!("{prefix}-n{i}"), &format!("{prefix}subj{i}"), "needs",
            &format!("stage{i}"), "multi", "2026-01-01", vec![sp]);
        ids.push(upsert_fact(store, &f).unwrap().fact_id);
    }
    let sp = support(&pid, &ptext, "Chain");
    let rf = spec_full(&format!("{prefix}-r"), &format!("{prefix}ringsubj"), "needs",
        &format!("{prefix}ringstage"), "multi", "2026-01-01", vec![sp]);
    let r = upsert_fact(store, &rf).unwrap().fact_id;
    for w in ids.windows(2) {
        edge(store, &w[0], &w[1], "depends_on");
    }
    edge(store, ids.last().unwrap(), &r, "depends_on");
    // The restoration ring: R depends on superseded P1 (restored through
    // P3), P3 depends back on R.
    edge(store, &r, &p1, "depends_on");
    edge(store, &p3, &r, "depends_on");
    (ids[0].clone(), r, p1, p3)
}

/// F2 exactness: the restoration-created ring enters at condensed depth
/// exactly MAX_EDGE_DEPTH. eval_depends condenses {R, P3} into a zero-cost
/// SCC, so the closure must agree — active, Complete, and consistent
/// across search, explain and profile. The pre-fix closure charged the
/// stored R -> P1 edge one extra hop (8 + 1 = 9) and degraded the whole
/// chain into needs_recheck.
#[test]
fn restoration_created_ring_exactly_at_depth_limit() {
    for hops in [7usize, 8] {
        let (_dir, mut store) = test_store();
        let prefix = format!("rr{hops}");
        let (head, _r, _p1, _p3) = restoration_ring_fixture(&mut store, &prefix, hops);
        let (explain, search, profile) = ring_consumer_statuses(&store, &head, "stage0", &format!("{prefix}subj0"), "2026-01-15");
        assert_eq!(explain, "active", "hops={hops}: explain active through the restoration ring");
        assert_eq!(search, "active", "hops={hops}: search agrees active");
        assert_eq!(profile, "active", "hops={hops}: profile agrees active");
        // Closure completeness must stay Complete: the depth-9 rejection of
        // the stored R -> P1 edge is absorbed once P1 materializes inside
        // P3's slot at condensed depth 8.
        let (_resp, _counters, completeness) = counted_explain(&store, &head);
        assert_eq!(completeness, crate::facts::truth::ResolutionCompleteness::Complete,
            "hops={hops}: no false DepthExceeded from the absorbed stored-edge rejection");
    }
}

/// F2 boundary: one hop past the cap the ring never materializes — the
/// chain degrades fail-closed and completeness reports DepthExceeded.
#[test]
fn restoration_created_ring_one_above_depth_limit() {
    let (_dir, mut store) = test_store();
    let (head, _r, _p1, _p3) = restoration_ring_fixture(&mut store, "rrx", 9);
    let (explain, search, profile) = ring_consumer_statuses_archived(&store, &head, "stage0", "rrxsubj0", "2026-01-15", true);
    assert_eq!(explain, "needs_recheck", "hops=9: explain fail-closed above the cap");
    assert_eq!(search, "needs_recheck", "hops=9: search agrees fail-closed");
    assert!(profile != "active", "hops=9: profile never presents the truncated chain as active");
    let (_resp, _counters, completeness) = counted_explain(&store, &head);
    assert_eq!(completeness, crate::facts::truth::ResolutionCompleteness::DepthExceeded,
        "hops=9: honest DepthExceeded when the ring genuinely never materializes");
}

/// F2 corrected-carrier parity: when a correction breaks the restoration
/// cycle — the carrier P3 is corrected out — the ring dissolves, the
/// premise loses its only carrier, and the targeted read must recompute
/// exactly the effective statuses full evaluation derives.
#[test]
fn corrected_restoration_carrier_breaks_cycle_and_matches_full_evaluation() {
    let (_dir, mut store) = test_store();
    let (head, r, p1, p3) = restoration_ring_fixture(&mut store, "rrc", 8);
    let (pid, ptext) = passage(&store, "rrc-ev");
    // Correct the restoration carrier: P3 is conclusively out, the Paris
    // value loses every carrier, the restoration collapses.
    let sp = support(&pid, &ptext, "Chain");
    let cf = spec_full("rrc-corr", "RrcCorr", "chainrel", "correction of the carrier", "multi", "2026-01-01", vec![sp]);
    let corrector = upsert_fact(&mut store, &cf).unwrap().fact_id;
    edge(&mut store, &corrector, &p3, "corrects");
    let as_of = "2026-01-15";
    // Complete evaluation is the oracle — the targeted read must agree
    // pointwise on every ring participant.
    let ids = vec![head.clone(), r.clone(), p1.clone(), p3.clone()];
    assert_targeted_matches_full(&store, &ids, as_of, "corrected-carrier ring");
    // And the degraded outcome is genuinely degraded — never active.
    let full = full_table_statuses(&store, as_of);
    assert!(full.get(&head).is_some_and(|s| s != "active"),
        "corrected carrier degrades the chain head: {:?}", full.get(&head));
}

/// F2 scope consistency: a restoration carrier written in the staging
/// scope forms the ring in staging reads but is invisible in prod — the
/// two scopes resolve consistently with their own complete evaluations,
/// and the closure's potential-restoration edges never cross claim lanes
/// in unscoped reads.
#[test]
fn scoped_restoration_ring_is_scope_consistent() {
    let (_dir, mut store) = test_store();
    imp(&mut store, entry("rrs-ev", "a", "alpha", "2026-01-01"), "Chain scoped ring evidence.");
    let (pid, ptext) = passage(&store, "rrs-ev");
    // Premise slot: P1 superseded, NO unscoped Paris carrier — the value
    // returns only through the staging-scoped P3.
    let p1 = write_grounded(&mut store, "rrs-p1", "rrs-p1", "RrsPrem", "lives_in", "Paris",
        "single", "2026-01-01", "2026-01-01");
    write_grounded(&mut store, "rrs-p2", "rrs-p2", "RrsPrem", "lives_in", "London",
        "single", "2026-01-02", "2026-01-02");
    let p3 = write_grounded_scoped(&mut store, "rrs-p3", "rrs-p3", "RrsPrem", "lives_in", "Paris",
        "single", "2026-01-03", "2026-01-03", "staging");
    let mut ids = Vec::new();
    for i in 0..8usize {
        let sp = support(&pid, &ptext, "Chain");
        let f = spec_full(&format!("rrs-n{i}"), &format!("rrssubj{i}"), "needs",
            &format!("stage{i}"), "multi", "2026-01-01", vec![sp]);
        ids.push(upsert_fact(&mut store, &f).unwrap().fact_id);
    }
    let sp = support(&pid, &ptext, "Chain");
    let rf = spec_full("rrs-r", "rrsringsubj", "needs", "rrsringstage", "multi", "2026-01-01", vec![sp]);
    let r = upsert_fact(&mut store, &rf).unwrap().fact_id;
    for w in ids.windows(2) {
        edge(&mut store, &w[0], &w[1], "depends_on");
    }
    edge(&mut store, ids.last().unwrap(), &r, "depends_on");
    edge(&mut store, &r, &p1, "depends_on");
    edge(&mut store, &p3, &r, "depends_on");
    let head = ids[0].clone();
    let as_of = "2026-01-15";
    // Staging read: the scoped carrier restores the premise, the ring
    // condenses, depth exactly 8 — the chain head is active.
    let staging_explain = graph_scoped_explain_status(&store, &head, as_of, "staging");
    assert_eq!(staging_explain, "active",
        "staging: scoped restoration carrier condenses the ring — active at depth 8");
    // Unscoped/prod read: the scoped carrier never enters the restoration
    // arrangement — no restoration edge can close the ring, so the closure
    // genuinely depth-truncates at the stored premise edge and degrades
    // conservatively. Complete unscoped evaluation has no such budget and
    // resolves the conclusive staleness exactly. The safety invariant:
    // the truncated read is never active and never LESS degraded than
    // complete evaluation — conservative divergence toward needs_recheck
    // is the documented closure behavior, never a resurrection.
    let full_unscoped = full_table_statuses(&store, as_of);
    let unscoped_explain = explain_status(&store, &head, as_of);
    assert_eq!(full_unscoped.get(&head).map(|s| s.as_str()), Some("stale_dependency"),
        "unscoped complete evaluation is conclusively stale");
    assert_ne!(unscoped_explain, "active",
        "unscoped: no cross-scope restoration — never active");
    assert!(matches!(unscoped_explain.as_str(), "stale_dependency" | "needs_recheck"),
        "unscoped: never less degraded than complete evaluation: {unscoped_explain}");
}


/// F2 revoked external premise: the restoration ring forms exactly, but
/// the ring head additionally depends on an external premise whose
/// evidence is revoked — conclusively dead truth in every read. The chain
/// degrades consistently with complete evaluation and is never active,
/// and the closure's depth accounting stays exact: truncating nothing,
/// completeness reports Complete because every materialized row genuinely
/// arrived.
#[test]
fn restoration_ring_with_revoked_external_premise() {
    let (_dir, mut store) = test_store();
    let (head, r, _p1, _p3) = restoration_ring_fixture(&mut store, "rrv", 8);
    // The external premise carries its OWN revision evidence so revoking
    // it leaves the rest of the fixture alive.
    let x = write_grounded(&mut store, "rrv-xrev", "rrv-x", "RrvExt", "chainrel", "external foundation",
        "multi", "2026-01-01", "2026-01-01");
    edge(&mut store, &r, &x, "depends_on");
    revoke(&store, "rrv-xrev", "alpha").unwrap();
    let as_of = "2026-01-15";
    // Complete evaluation is the oracle — the dead external premise
    // degrades the ring head and with it the whole chain, never active.
    let full = full_table_statuses(&store, as_of);
    assert!(full.get(&head).is_some_and(|s| s != "active"),
        "revoked external premise degrades the chain head: {:?}", full.get(&head));
    assert!(full.get(&r).is_some_and(|s| s != "active"),
        "the ring head itself degrades: {:?}", full.get(&r));
    // The targeted read agrees pointwise — never active, never less
    // degraded than complete evaluation.
    assert_targeted_matches_full(&store, &[head.clone(), r.clone()], as_of, "revoked-external ring");
}
