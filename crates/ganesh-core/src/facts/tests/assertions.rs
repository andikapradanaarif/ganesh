use super::*;

#[test]
fn single_slot_belief_revision_preserves_latest_and_historical_truth() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "r1");
    let paris = support(&pid, &text, "Alice lives in Paris");
    let berlin = support(&pid, &text, "Alice lives in Berlin");
    upsert_fact(&mut store, &spec("old", "Paris", "single", "2026-01-01", vec![paris])).unwrap();
    upsert_fact(&mut store, &spec("new", "Berlin", "single", "2026-02-01", vec![berlin])).unwrap();

    let now = search_facts(&store, &projects(), "Alice lives_in", "2026-02-15", "", false, 10).unwrap();
    assert_eq!(now.status, "ok");
    assert_eq!(now.facts.len(), 1);
    assert_eq!(now.facts[0].object, "Berlin");
    assert_eq!(now.facts[0].status, "active");

    let then = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(then.status, "ok");
    assert_eq!(then.facts.len(), 1);
    assert_eq!(then.facts[0].object, "Paris");
    assert_eq!(then.facts[0].status, "superseded");
    assert_eq!(then.facts[0].valid_until.as_deref(), Some("2026-02-01"));
}


#[test]
fn equal_authority_contradiction_surfaces_conflicting_evidence() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "r1");
    upsert_fact(&mut store, &spec("left", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    upsert_fact(&mut store, &spec("right", "Berlin", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Berlin")])).unwrap();
    let out = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.status, "conflicting_evidence");
    assert_eq!(out.facts.len(), 2);
    assert!(out.facts.iter().all(|f| f.status == "conflicted" && !f.citations.is_empty()));
}


#[test]
fn revocation_and_selective_purge_fail_closed_without_quote_residue() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "r1");
    upsert_fact(&mut store, &spec("k", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    revoke(&store, "r1", "alpha").unwrap();
    let out = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.status, "insufficient_context");
    delete_revision(&store, "r1").unwrap();
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_supports"), 0, "purged passage support rows must be removed");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_supports WHERE span_digest LIKE '%Alice%'"), 0);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1, "durable fact rows are not deleted, but lose visibility");
}


#[test]
fn fact_scope_is_enforced_independently_of_tier1_support_eligibility() {
    let (_d, mut store) = test_store();
    // Unscoped Tier-1 evidence is eligible in every scoped read and may ground
    // a scoped fact, but the derived fact itself is admitted only for its own
    // scope (or, when unscoped, as the base belief for every scope).
    imp(&mut store, entry("rs-global", "scope-article", "alpha", "2026-01-01"), "Alice uses Postgres.");
    let (pid, text) = passage(&store, "rs-global");
    let mut sp = spec("scoped-fact", "Postgres", "single", "2026-01-01", vec![support(&pid, &text, "Alice uses Postgres")]);
    sp.predicate = "primary_db".into();
    sp.scope = "prod".into();
    upsert_fact(&mut store, &sp).unwrap();
    let staging = search_facts(&store, &projects(), "Alice primary_db", "2026-01-15", "staging", false, 10).unwrap();
    assert_eq!(staging.status, "insufficient_context", "a prod fact must not leak into staging merely because its evidence is unscoped");
    let prod = search_facts(&store, &projects(), "Alice primary_db", "2026-01-15", "prod", false, 10).unwrap();
    assert_eq!(prod.status, "ok");
    assert_eq!(prod.facts[0].scope, "prod");
}


#[test]
fn support_eligibility_is_the_complete_cross_project_visibility_rule() {
    let (_d, mut store) = test_store();
    let mut e = entry("shared-r1", "shared", "alpha", "2026-01-01");
    e.audience = "beta".into();
    imp(&mut store, e, "Alice lives in Paris.");
    let (pid, text) = passage(&store, "shared-r1");
    upsert_fact(&mut store, &spec("shared-fact", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let beta = vec!["beta".to_string()];
    let out = search_facts(&store, &beta, "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.status, "ok", "explicitly shared tier-1 support carries the derived fact");
    assert_eq!(out.facts[0].object, "Paris");
    revoke(&store, "shared-r1", "beta").unwrap();
    let out = search_facts(&store, &beta, "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.status, "insufficient_context", "revoking the support withdraws the fact even though the durable row remains");
}


#[test]
fn stale_archiving_hides_hot_reads_but_never_deletes_history() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "r1");
    upsert_fact(&mut store, &spec("k", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let report = archive_stale_facts(&store, &StalenessPolicy { as_of: "2035-01-01".into(), stale_after_days: 30 }).unwrap();
    assert_eq!(report.archived, 1);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1);
    let hidden = search_facts(&store, &projects(), "Alice lives_in", "2035-01-02", "", false, 10).unwrap();
    assert_eq!(hidden.status, "insufficient_context");
    let explicit = search_facts(&store, &projects(), "Alice lives_in", "2035-01-02", "", true, 10).unwrap();
    assert_eq!(explicit.status, "ok");
    assert_eq!(explicit.facts[0].staleness_tier, "archived");

    // A fresh mention of an archived-but-still-active fact is the same durable
    // belief, not a new row: it folds into the archived fact and the new
    // confirmation makes that fact hot again.
    let reconfirmed = upsert_fact(&mut store, &spec("k-reconfirm", "Paris", "single", "2035-01-02", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    assert_eq!(reconfirmed.status, "merged");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1);
    let hot_again = search_facts(&store, &projects(), "Alice lives_in", "2035-01-02", "", false, 10).unwrap();
    assert_eq!(hot_again.status, "ok");
    assert_eq!(hot_again.facts[0].staleness_tier, "hot");
}


#[test]
fn scoped_correction_overlays_base_belief_without_retracting_other_scopes() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("scp", "scope-correction", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "scp");
    upsert_fact(&mut store, &spec("base", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let mut correction = spec("prod-correction", "Berlin", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Berlin")]);
    correction.scope = "prod".into();
    upsert_fact(&mut store, &correction).unwrap();

    let prod = search_facts(&store, &projects(), "Alice lives_in", "2026-02-15", "prod", false, 10).unwrap();
    assert_eq!(prod.status, "ok");
    assert_eq!(prod.facts.len(), 1, "scoped correction must overlay the base belief, got {:?}", prod.facts);
    assert_eq!(prod.facts[0].object, "Berlin");

    let staging = search_facts(&store, &projects(), "Alice lives_in", "2026-02-15", "staging", false, 10).unwrap();
    assert_eq!(staging.status, "ok");
    assert_eq!(staging.facts.len(), 1);
    assert_eq!(staging.facts[0].object, "Paris", "prod-only correction must not retract staging truth");

    imp(&mut store, entry("scp-global", "scope-global-correction", "alpha", "2026-03-01"), "Alice lives in Madrid.");
    let (pg, tg) = passage(&store, "scp-global");
    upsert_fact(&mut store, &spec("global-correction", "Madrid", "single", "2026-03-01", vec![support(&pg, &tg, "Alice lives in Madrid")])).unwrap();
    for read_scope in ["prod", "staging"] {
        let current = search_facts(&store, &projects(), "Alice lives_in", "2026-03-15", read_scope, false, 10).unwrap();
        assert_eq!(current.facts.len(), 1);
        assert_eq!(current.facts[0].object, "Madrid", "a newer unscoped correction applies in every scope");
    }
}


#[test]
fn out_of_order_write_repairs_preceding_valid_interval() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ooo", "out-of-order", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Rome. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "ooo");
    upsert_fact(&mut store, &spec("paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    upsert_fact(&mut store, &spec("berlin", "Berlin", "single", "2026-03-01", vec![support(&pid, &text, "Alice lives in Berlin")])).unwrap();
    upsert_fact(&mut store, &spec("rome", "Rome", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Rome")])).unwrap();

    let feb = search_facts(&store, &projects(), "Alice lives_in", "2026-02-15", "", false, 10).unwrap();
    assert_eq!(feb.status, "ok");
    assert_eq!(feb.facts.len(), 1, "overlapping intervals leaked: {:?}", feb.facts);
    assert_eq!(feb.facts[0].object, "Rome");
    assert_eq!(feb.facts[0].valid_until.as_deref(), Some("2026-03-01"));
    let jan = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(jan.facts[0].valid_until.as_deref(), Some("2026-02-01"), "Paris must end at Rome, not Berlin");
}


#[test]
fn closed_conflict_interval_survives_resolution_and_later_update() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("conf", "conflict-line", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin. Alice lives in Rome. Alice lives in Madrid.");
    let (pid, text) = passage(&store, "conf");
    upsert_fact(&mut store, &spec("c-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    upsert_fact(&mut store, &spec("c-berlin", "Berlin", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Berlin")])).unwrap();
    upsert_fact(&mut store, &spec("c-rome", "Rome", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Rome")])).unwrap();
    upsert_fact(&mut store, &spec("c-madrid", "Madrid", "single", "2026-03-01", vec![support(&pid, &text, "Alice lives in Madrid")])).unwrap();

    let t15 = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(t15.status, "conflicting_evidence");
    assert_eq!(t15.facts.len(), 2);
    assert!(t15.facts.iter().all(|f| f.valid_until.as_deref() == Some("2026-02-01")), "conflict closure was overwritten: {:?}", t15.facts);
    let t25 = search_facts(&store, &projects(), "Alice lives_in", "2026-02-15", "", false, 10).unwrap();
    assert_eq!(t25.facts.len(), 1);
    assert_eq!(t25.facts[0].object, "Rome");
    assert_eq!(t25.facts[0].valid_until.as_deref(), Some("2026-03-01"));
    let t35 = search_facts(&store, &projects(), "Alice lives_in", "2026-03-15", "", false, 10).unwrap();
    assert_eq!(t35.facts.len(), 1);
    assert_eq!(t35.facts[0].object, "Madrid");
    assert_eq!(t35.facts[0].status, "active");
}


#[test]
fn late_arriving_fact_can_ground_superseded_historical_evidence() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("hist1", "history", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let mut e2 = entry("hist2", "history", "alpha", "2026-03-01");
    e2.effective_from = Some("2026-03-01".into());
    e2.supersedes = Some("hist1".into());
    e2.supersede_mode = "full".into();
    imp(&mut store, e2, "Alice lives in Berlin.");
    let (p1, t1) = passage(&store, "hist1");
    let (p2, t2) = passage(&store, "hist2");
    upsert_fact(&mut store, &spec("hist-new", "Berlin", "single", "2026-03-01", vec![support(&p2, &t2, "Alice lives in Berlin")])).unwrap();
    // The correction is already current when this older fact is written. Its
    // January evidence is nevertheless valid historical evidence at January.
    upsert_fact(&mut store, &spec("hist-old", "Paris", "single", "2026-01-01", vec![support(&p1, &t1, "Alice lives in Paris")])).unwrap();
    let jan = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(jan.facts.len(), 1);
    assert_eq!(jan.facts[0].object, "Paris");
    let mar = search_facts(&store, &projects(), "Alice lives_in", "2026-03-15", "", false, 10).unwrap();
    assert_eq!(mar.facts[0].object, "Berlin");
}


#[test]
fn multi_support_fact_persists_citations_and_fails_closed_after_full_revocation() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ms-r1", "ms-a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("ms-r2", "ms-b", "alpha", "2026-01-01"), "Alice lives in Paris, confirmed again.");
    imp(&mut store, entry("ms-r3", "ms-c", "alpha", "2026-01-01"), "Alice lives in Paris according to records.");
    let supports = [
        ("ms-r1", "Alice lives in Paris"),
        ("ms-r2", "Alice lives in Paris"),
        ("ms-r3", "Alice lives in Paris"),
    ].iter().map(|(revision, needle)| {
        let (pid, text) = passage(&store, revision);
        support(&pid, &text, needle)
    }).collect::<Vec<_>>();
    let receipt = upsert_fact(&mut store, &spec("multi-support", "Paris", "single", "2026-01-03", supports)).unwrap();
    assert_eq!(receipt.status, "inserted");
    let support_count: i64 = store.conn.query_row(
        "SELECT COUNT(*) FROM fact_supports WHERE fact_id = ?1", params![receipt.fact_id], |r| r.get(0),
    ).unwrap();
    assert_eq!(support_count, 3, "all verified verbatim supports must persist");

    let citations_at = |store: &Store| {
        let out = search_facts(store, &projects(), "Where does Alice live?", "2026-01-15", "", false, 10).unwrap();
        if out.status == "insufficient_context" {
            assert!(out.facts.is_empty());
            return Vec::new();
        }
        assert_eq!(out.status, "ok");
        assert_eq!(out.facts.len(), 1);
        out.facts[0].citations.clone()
    };
    let initial = citations_at(&store);
    assert_eq!(initial.len(), 3, "search must expose one valid citation per live support");
    assert_eq!(initial.iter().collect::<std::collections::HashSet<_>>().len(), 3);

    revoke(&store, "ms-r1", "alpha").unwrap();
    let after_one = citations_at(&store);
    assert_eq!(after_one.len(), 2, "one revoked support must not hide the surviving supports");
    assert!(after_one.iter().all(|token| initial.contains(token)));
    revoke(&store, "ms-r2", "alpha").unwrap();
    assert_eq!(citations_at(&store).len(), 1);
    revoke(&store, "ms-r3", "alpha").unwrap();
    assert!(citations_at(&store).is_empty(), "fact must fail closed after every support is revoked");
}


#[test]
fn asserted_at_uses_visible_support_occurred_at_with_backdated_valid_from() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("assert-r", "assert", "alpha", "2023-10-30"), "Alice attended five sessions last year.");
    let (pid, text) = passage(&store, "assert-r");
    let mut f = spec("asserted-backdated", "five sessions last year", "multi", "2022-10-30", vec![support(&pid, &text, "five sessions last year")]);
    f.predicate = "attended".into();
    upsert_fact(&mut store, &f).unwrap();
    let out = search_facts(&store, &projects(), "Alice sessions", "2023-10-31", "", false, 10).unwrap();
    assert_eq!(out.facts[0].valid_from, "2022-10-30");
    assert_eq!(out.facts[0].asserted_at, "2023-10-30");
    let profile = crate::facts::profile::build_entity_profiles(&store, &projects(), "Alice sessions", "2023-10-31", "", false, 10).unwrap();
    let item = profile.entity_profiles[0].categories.iter().flat_map(|c| c.items.iter()).next().unwrap();
    assert_eq!(item.asserted_at, "2023-10-30");
}


#[test]
fn tag_projection_tracks_revision_revocation() {
    let (_d, mut store) = test_store();
    for rev in ["a", "b"] {
        imp(&mut store, entry(rev, rev, "alpha", "2026-01-01"), "Alice lives in Paris.");
        let (id, text) = passage(&store, rev);
        let mut f = spec(rev, "Paris", "single", "2026-01-01", vec![support(&id, &text, "Paris")]);
        f.tags = vec![rev.into()];
        upsert_fact(&mut store, &f).unwrap();
    }
    let check = |expected: &[&str]| {
        let hits = search_facts(&store, &projects(), "Alice", "2026-02-01", "", false, 5).unwrap();
        assert_eq!(hits.facts[0].tags, expected);
        let profiles = profile::build_entity_profiles(&store, &projects(), "Alice", "2026-02-01", "", false, 5).unwrap();
        assert_eq!(profiles.entity_profiles[0].categories[0].items[0].tags, expected);
    };
    check(&["a", "b"]);
    revoke(&store, "b", "alpha").unwrap();
    check(&["a"]);
}


#[test]
fn singleton_conflict_projection_is_identical_across_all_six_ingestion_orders() {
    let mut projections = Vec::new();
    for order in permutations(&["jan1paris", "jan1berlin", "jan2paris"]) {
        let (_d, mut store) = test_store();
        let scene = conflict_scene(&mut store);
        for key in &order {
            upsert_fact(&mut store, &scene[key]).unwrap();
        }
        projections.push((
            search_projection(&store, "2026-01-01"),
            search_projection(&store, "2026-01-02"),
            search_projection(&store, "2026-01-12"),
            profile_projection(&store, "2026-01-01"),
            profile_projection(&store, "2026-01-12"),
        ));
    }
    for (i, projection) in projections.iter().enumerate().skip(1) {
        assert_eq!(&projections[0], projection, "permutation {i} diverges from the first ingestion order");
    }
    let (jan1, jan2, jan12, prof_jan1, prof_jan12) = &projections[0];
    // At the conflicted instant both rival objects survive as conflicted
    // evidence; neither may win silently.
    assert_eq!(jan1.0, "conflicting_evidence", "Jan 1 must surface the open conflict: {jan1:?}");
    assert!(jan1.1.iter().any(|o| o.starts_with("Paris:")), "Paris present at Jan 1: {jan1:?}");
    assert!(jan1.1.iter().any(|o| o.starts_with("Berlin:")), "Berlin present at Jan 1: {jan1:?}");
    // The January 2 reconfirmation closes the conflict deterministically.
    assert_eq!(jan2.0, "ok", "Jan 2 must resolve to a single belief: {jan2:?}");
    assert_eq!(jan2.1, vec!["Paris:active:2026-01-02".to_string()], "active Paris from Jan 2: {jan2:?}");
    assert_eq!(jan12.0, "ok");
    assert_eq!(jan12.1, vec!["Paris:active:2026-01-02".to_string()]);
    // Profiles agree with search on what is currently true.
    assert!(prof_jan1.is_empty(), "conflicted rows are never profile facts: {prof_jan1:?}");
    assert_eq!(prof_jan12, &vec!["Paris:2026-01-02".to_string()], "profile shows the resolved belief: {prof_jan12:?}");
}


#[test]
fn singleton_out_of_order_return_projection_is_identical_across_all_six_orders() {
    // Paris in January, Berlin in February, Paris again in March: every
    // ingestion order must replay the same history at every instant.
    let setup = |store: &mut Store| {
        imp(&mut *store, entry("tp1", "cities", "alpha", "2026-01-01"), "Alice lives in Paris.");
        imp(&mut *store, entry("tb2", "cities", "alpha", "2026-02-01"), "Alice lives in Berlin.");
        imp(&mut *store, entry("tp3", "cities", "alpha", "2026-03-01"), "Alice lives in Paris.");
        let (pp1, xp1) = passage(&*store, "tp1");
        let (pb2, xb2) = passage(&*store, "tb2");
        let (pp3, xp3) = passage(&*store, "tp3");
        let mut out = std::collections::HashMap::new();
        out.insert("jan".to_string(), spec("k-jan", "Paris", "single", "2026-01-01", vec![support(&pp1, &xp1, "Alice lives in Paris")]));
        out.insert("feb".to_string(), spec("k-feb", "Berlin", "single", "2026-02-01", vec![support(&pb2, &xb2, "Alice lives in Berlin")]));
        out.insert("mar".to_string(), spec("k-mar", "Paris", "single", "2026-03-01", vec![support(&pp3, &xp3, "Alice lives in Paris")]));
        out
    };
    let mut projections = Vec::new();
    for order in permutations(&["jan", "feb", "mar"]) {
        let (_d, mut store) = test_store();
        let scene = setup(&mut store);
        for key in &order {
            upsert_fact(&mut store, &scene[key]).unwrap();
        }
        projections.push((
            search_projection(&store, "2026-01-15"),
            search_projection(&store, "2026-02-15"),
            search_projection(&store, "2026-03-15"),
        ));
    }
    for (i, projection) in projections.iter().enumerate().skip(1) {
        assert_eq!(&projections[0], projection, "permutation {i} diverges");
    }
    let (jan, feb, mar) = &projections[0];
    assert_eq!(jan.1, vec!["Paris:superseded:2026-01-01".to_string()], "January is the closed Paris interval: {jan:?}");
    assert_eq!(feb.1, vec!["Berlin:superseded:2026-02-01".to_string()], "February is the closed Berlin interval: {feb:?}");
    assert_eq!(mar.1, vec!["Paris:active:2026-03-01".to_string()], "March is Paris again: {mar:?}");
}


#[test]
fn singleton_revoking_conflict_side_heals_the_conflict_retroactively() {
    let (_d, mut store) = test_store();
    let scene = conflict_scene(&mut store);
    upsert_fact(&mut store, &scene["jan1paris"]).unwrap();
    upsert_fact(&mut store, &scene["jan1berlin"]).unwrap();
    assert_eq!(search_projection(&store, "2026-01-01").0, "conflicting_evidence");
    revoke(&store, "cb1", "alpha").unwrap();
    assert_eq!(search_projection(&store, "2026-01-01").1, vec!["Paris:active:2026-01-01".to_string()], "revoking Berlin heals Jan 1 to plain Paris");
}


#[test]
fn membership_reverse_onset_and_earliest_revocation_shift_onset_deterministically() {
    let build = |revoke_revision: Option<&str>| {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("mj2", "club", "alpha", "2026-01-02"), "Alice joined the chess club.");
        imp(&mut store, entry("mj1", "club", "alpha", "2026-01-01"), "Alice joined the chess club.");
        let (pj2, tj2) = passage(&store, "mj2");
        let (pj1, tj1) = passage(&store, "mj1");
        // Reverse ingestion order: the January evidence arrives AFTER February.
        let mut feb = spec("k-m2", "the chess club", "multi", "2026-01-02", vec![support(&pj2, &tj2, "Alice joined the chess club")]);
        feb.predicate = "member_of".into();
        upsert_fact(&mut store, &feb).unwrap();
        let mut jan = spec("k-m1", "the chess club", "multi", "2026-01-01", vec![support(&pj1, &tj1, "Alice joined the chess club")]);
        jan.predicate = "member_of".into();
        upsert_fact(&mut store, &jan).unwrap();
        if let Some(rev) = revoke_revision {
            revoke(&store, rev, "alpha").unwrap();
        }
        (store, _d)
    };
    let visible = |store: &Store, as_of: &str| {
        let hits = search_facts(store, &projects(), "Alice member_of chess", as_of, "", false, 10).unwrap();
        hits.facts.iter().map(|f| (f.object.clone(), f.valid_from.clone())).collect::<Vec<_>>()
    };
    // Baseline: reverse-order ingestion converges on the January onset.
    let (store, _d1) = build(None);
    assert_eq!(visible(&store, "2026-01-01"), vec![("the chess club".to_string(), "2026-01-01".to_string())], "Jan 2 then Jan 1 still means Jan 1 onset");
    drop(store);
    let (store, _d2) = build(None);
    let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "Alice chess club", "2026-01-01", "", false, 80).unwrap();
    let objects: Vec<&str> = profiles.entity_profiles.iter().flat_map(|e| e.categories.iter()).flat_map(|c| c.items.iter()).map(|i| i.object.as_str()).collect();
    assert!(objects.contains(&"the chess club"), "profiles agree on the January onset: {objects:?}");
    drop(store);
    // Revoking the earliest assertion shifts onset forward to January 2.
    let (store, _d3) = build(Some("mj1"));
    assert!(visible(&store, "2026-01-01").is_empty(), "revoked onset must never be claimed");
    assert_eq!(visible(&store, "2026-01-02"), vec![("the chess club".to_string(), "2026-01-02".to_string())], "onset shifts to the surviving evidence");
    drop(store);
    // Revoking the LATEST assertion leaves the January onset intact.
    let (store, _d4) = build(Some("mj2"));
    assert_eq!(visible(&store, "2026-01-01"), vec![("the chess club".to_string(), "2026-01-01".to_string())], "onset never moves backward");
}


#[test]
fn joint_support_groups_fail_closed_as_units_while_disjuncts_survive() {
    let (_d, mut store) = test_store();
    for (rev, text) in [
        ("ja", "Alice lives in Paris, said source A."),
        ("jb", "Alice lives in Paris, confirmed jointly."),
        ("jc", "Alice lives in Paris, said source C."),
        ("jd", "Alice lives in Paris, confirmed by D."),
        ("je", "Alice lives in Paris, independent E."),
    ] {
        imp(&mut store, entry(rev, "cities", "alpha", "2026-01-01"), text);
    }
    let span_for = |store: &Store, rev: &str, needle: &str| {
        let (pid, text) = passage(store, rev);
        support(&pid, &text, needle)
    };
    let (sa, sb, sc, sd, se) = (
        span_for(&store, "ja", "Alice lives in Paris"),
        span_for(&store, "jb", "Alice lives in Paris"),
        span_for(&store, "jc", "Alice lives in Paris"),
        span_for(&store, "jd", "Alice lives in Paris"),
        span_for(&store, "je", "Alice lives in Paris"),
    );
    let mut f = spec("k-joint", "Paris", "single", "2026-01-01", vec![]);
    f.support_groups = vec![vec![sa, sb], vec![sc, sd]];
    upsert_fact(&mut store, &f).unwrap();
    let visible = |store: &Store| {
        let hits = search_facts(store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
        hits.facts.iter().flat_map(|f| f.citations.clone()).collect::<Vec<_>>()
    };
    let token_of = |store: &Store, rev: &str| {
        let (pid, _) = passage(store, rev);
        crate::citation::token_for(&pid)
    };
    assert_eq!(visible(&store).len(), 4, "both complete groups cite: {:?}", visible(&store));
    // Breaking the (A AND B) group leaves (C AND D) standing alone.
    revoke(&store, "ja", "alpha").unwrap();
    let cites = visible(&store);
    assert_eq!(cites.len(), 2, "only the surviving disjunct cites: {cites:?}");
    assert!(cites.contains(&token_of(&store, "jc")) && cites.contains(&token_of(&store, "jd")));
    assert!(!cites.contains(&token_of(&store, "jb")), "even the intact half of the broken group withdraws");
    // Breaking one span of the second group kills the whole claim.
    revoke(&store, "jc", "alpha").unwrap();
    assert!(visible(&store).is_empty(), "no complete group means no claim");
    let hits = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(hits.status, "insufficient_context");
    // A new independent single-span group restores the claim.
    let mut restore = spec("k-joint-e", "Paris", "single", "2026-01-01", vec![se]);
    restore.support_groups = vec![];
    let receipt = upsert_fact(&mut store, &restore).unwrap();
    assert_eq!(receipt.status, "merged", "same-time evidence folds into the existing fact");
    let cites = visible(&store);
    assert_eq!(cites, vec![token_of(&store, "je")], "the new independent group re-grounds the claim: {cites:?}");
}


/// C2: revoking half of a joint (A AND B) group withdraws the claim, and
/// purging the revoked half NEVER resurrects it — the surviving span alone
/// is not a complete group, and the compliance cascade removes the broken
/// group's rows wholesale.
#[test]
fn joint_group_revoke_then_purge_never_resurrects_claim() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ja", "a", "alpha", "2026-01-01"), "Alice has a dog.");
    imp(&mut store, entry("jb", "a", "alpha", "2026-01-01"), "Alice has a cat.");
    let (pida, texta) = passage(&store, "ja");
    let (pidb, textb) = passage(&store, "jb");
    let sa = support(&pida, &texta, "Alice has a dog");
    let sb = support(&pidb, &textb, "Alice has a cat");
    let mut f = spec("kjoint", "pets", "multi", "2026-01-01", vec![]);
    f.predicate = "owns".into();
    f.support_groups = vec![vec![sa, sb]];
    let fact_id = upsert_fact(&mut store, &f).unwrap().fact_id;

    let rows = fact_statuses(&store, "Alice pets", "2026-01-15", false);
    assert!(rows.iter().any(|(o, _)| o == "pets"), "jointly grounded baseline: {rows:?}");

    // Revoking HALF the joint group withdraws the claim even though the
    // other half remains fully eligible.
    revoke(&store, "ja", "alpha").unwrap();
    let rows = fact_statuses(&store, "Alice pets", "2026-01-15", true);
    assert!(!rows.iter().any(|(o, _)| o == "pets"), "half-revoked joint group withdrawn: {rows:?}");

    // Purging the revoked half must NOT resurrect the claim: the surviving
    // span is never a complete one-span group.
    delete_revision(&store, "ja").unwrap();
    let rows = fact_statuses(&store, "Alice pets", "2026-01-15", true);
    assert!(!rows.iter().any(|(o, _)| o == "pets"), "purge must never resurrect: {rows:?}");

    // The broken group's rows are cascaded away entirely — zero residue.
    let residue = count(&store, &format!(
        "SELECT COUNT(*) FROM fact_support_groups WHERE assertion_id IN (SELECT assertion_id FROM fact_assertions WHERE fact_id = '{fact_id}')"));
    assert_eq!(residue, 0, "whole-group cascade leaves no rows");
}


/// C4(a): object entity enrichment is projected from surviving eligible
/// assertions. Write 1 grounds the object as a bare literal; write 2 merges
/// an entity-enriched assertion into the same fact. Revoking the enriching
/// revision must keep the fact alive with object_entity_id projected back
/// to None — never collapsed by a stale enrichment mismatch.
#[test]
fn revoking_object_enrichment_restores_literal_identity_without_collapse() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("oe1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("oe2", "a", "alpha", "2026-01-02"), "Alice lives in Paris still.");
    let (pid1, text1) = passage(&store, "oe1");
    let (pid2, text2) = passage(&store, "oe2");
    let s1 = support(&pid1, &text1, "Alice lives in Paris");
    let s2 = support(&pid2, &text2, "Alice lives in Paris");
    let mut w1 = spec("koe1", "Paris", "single", "2026-01-01", vec![s1]);
    w1.object_entity = None;
    let fact_id = upsert_fact(&mut store, &w1).unwrap().fact_id;
    let mut w2 = spec("koe2", "Paris", "single", "2026-01-01", vec![s2]);
    w2.object_entity = Some("Paris".into());
    let merged = upsert_fact(&mut store, &w2).unwrap();
    assert_eq!(merged.fact_id, fact_id, "enrichment merges into the same fact");

    // Revoke the enriching revision: the surviving evidence is the bare
    // literal write only.
    revoke(&store, "oe2", "alpha").unwrap();

    // In-memory projection: object_entity_id is None again (E9 provenance).
    let eligible = crate::store::eligible_revisions(&store, &projects(), "2026-01-15", "").unwrap();
    let mut facts = load_all_facts(&store).unwrap();
    let _readout = project_assertion_state(&store, &mut facts, &eligible, unix_seconds_from_iso("2026-01-15").unwrap()).unwrap();
    let projected = facts.iter().find(|f| f.fact_id == fact_id).expect("fact present");
    assert_eq!(projected.object_entity_id, None, "enrichment projected away: {projected:?}");

    // And the fact survives every read path — never silently collapsed.
    let rows = fact_statuses(&store, "Alice", "2026-01-15", false);
    assert!(rows.iter().any(|(o, s)| o == "Paris" && s == "active"), "fact alive after enrichment revocation: {rows:?}");
    let profiles = profile::build_entity_profiles(&store, &projects(), "Alice", "2026-01-15", "", false, 10).unwrap();
    let alice = profiles.entity_profiles.iter().find(|p| p.entity == "Alice").expect("alice profile");
    let objects: Vec<&str> = alice.categories.iter().flat_map(|c| c.items.iter().map(|i| i.object.as_str())).collect();
    assert!(objects.contains(&"Paris"), "profiles keep the fact: {objects:?}");
}


/// D3: future assertions never leak backward into historical citations,
/// tags or asserted_at — even when multiple same-object writes merge into
/// one fact across an interruption.
#[test]
fn merged_future_assertions_never_leak_into_historical_reads() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("mj", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("mm", "a", "alpha", "2026-03-01"), "Alice lives in Paris.");
    imp(&mut store, entry("mb", "a", "alpha", "2026-02-01"), "Alice lives in Berlin.");
    let (pj, tj) = passage(&store, "mj");
    let (pm, tm) = passage(&store, "mm");

    // Write Jan Paris and Mar Paris FIRST so they merge into one fact while
    // the row is still open, then write Feb Berlin — the interruption.
    let mut w1 = spec("kmj", "Paris", "single", "2026-01-01", vec![support(&pj, &tj, "Alice lives in Paris")]);
    w1.tags = vec!["old".into()];
    let paris = upsert_fact(&mut store, &w1).unwrap().fact_id;
    let mut w2 = spec("kmm", "Paris", "single", "2026-03-01", vec![support(&pm, &tm, "Alice lives in Paris")]);
    w2.tags = vec!["new".into()];
    let merged = upsert_fact(&mut store, &w2).unwrap();
    assert_eq!(merged.fact_id, paris, "jan and mar paris merge into one fact");
    write_grounded(&mut store, "mb2", "kmb", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");

    let jan_token = crate::citation::token_for(&pj);
    let mar_token = crate::citation::token_for(&pm);

    // Historical January as_of: Paris backed ONLY by January evidence —
    // zero March leakage in citations, tags or assertion time.
    let out = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", true, 10).unwrap();
    let paris_hit = out.facts.iter().find(|h| h.object == "Paris").unwrap_or_else(|| panic!("paris present in january: {:?}", out.facts));
    assert!(paris_hit.citations.contains(&jan_token), "january citation present: {:?}", paris_hit.citations);
    assert!(!paris_hit.citations.contains(&mar_token), "march citation must not leak backward: {:?}", paris_hit.citations);
    assert_eq!(paris_hit.tags, vec!["old".to_string()], "only the january tag: {:?}", paris_hit.tags);
    assert!(!paris_hit.asserted_at.starts_with("2026-03"), "asserted_at never from march: {:?}", paris_hit.asserted_at);

    // March as_of: the post-interruption return is backed by March evidence.
    let out = search_facts(&store, &projects(), "Alice lives_in", "2026-03-15", "", true, 10).unwrap();
    let paris_hit = out.facts.iter().find(|h| h.object == "Paris").unwrap_or_else(|| panic!("paris present in march: {:?}", out.facts));
    assert!(paris_hit.citations.contains(&mar_token), "march citation present: {:?}", paris_hit.citations);
    assert!(paris_hit.tags.contains(&"new".to_string()), "march tag present: {:?}", paris_hit.tags);
}


/// Four consecutive singleton writes (Jan Paris, Feb Berlin, Mar Paris,
/// Apr Tokyo) ingested in every one of the 24 orders must replay the exact
/// same logical projection — object, status, valid interval and citation
/// tokens — at every instant.
#[test]
fn four_assertion_timeline_projection_is_identical_across_all_24_ingestion_orders() {
    let setup = |store: &mut Store| {
        imp(&mut *store, entry("q1", "cities", "alpha", "2026-01-01"), "Alice lives in Paris.");
        imp(&mut *store, entry("q2", "cities", "alpha", "2026-02-01"), "Alice lives in Berlin.");
        imp(&mut *store, entry("q3", "cities", "alpha", "2026-03-01"), "Alice lives in Paris.");
        imp(&mut *store, entry("q4", "cities", "alpha", "2026-04-01"), "Alice lives in Tokyo.");
        let mut out = std::collections::HashMap::new();
        for (key, rev, object, vf) in [
            ("jan", "q1", "Paris", "2026-01-01"),
            ("feb", "q2", "Berlin", "2026-02-01"),
            ("mar", "q3", "Paris", "2026-03-01"),
            ("apr", "q4", "Tokyo", "2026-04-01"),
        ] {
            let (pid, ptext) = passage(&*store, rev);
            out.insert(key.to_string(), spec_full(&format!("k24-{key}"), "Alice", "lives_in", object, "single", vf,
                vec![support(&pid, &ptext, &format!("Alice lives in {object}"))]));
        }
        out
    };
    let projection = |store: &Store, as_of: &str| {
        let hits = search_facts(store, &projects(), "Alice lives_in", as_of, "", true, 10).unwrap();
        let mut rows: Vec<String> = hits.facts.iter().map(|f| {
            let mut cites = f.citations.clone();
            cites.sort();
            format!("{}:{}:{}->{}:{}", f.object, f.status, f.valid_from,
                f.valid_until.as_deref().unwrap_or("-"), cites.join("+"))
        }).collect();
        rows.sort();
        rows
    };
    let as_ofs = ["2026-01-15", "2026-02-15", "2026-03-15", "2026-04-15"];
    let mut projections = Vec::new();
    for order in permutations(&["jan", "feb", "mar", "apr"]) {
        assert_eq!(order.len(), 4);
        let (_d, mut store) = test_store();
        let scene = setup(&mut store);
        for key in &order {
            upsert_fact(&mut store, &scene[key]).unwrap();
        }
        projections.push(as_ofs.iter().map(|as_of| projection(&store, as_of)).collect::<Vec<_>>());
    }
    assert_eq!(projections.len(), 24, "4! = 24 ingestion orders");
    for (i, proj) in projections.iter().enumerate().skip(1) {
        assert_eq!(&projections[0], proj, "permutation {i} diverges from the first ingestion order");
    }
    // And the canonical timeline is exactly the expected one: each interval
    // closed by its successor, Tokyo open-ended and active in April.
    let [jan, feb, mar, apr] = &projections[0][..] else { panic!("four as_of projections") };
    assert!(jan.iter().any(|r| r.starts_with("Paris:superseded:2026-01-01->2026-02-01")), "January Paris closed by February: {jan:?}");
    assert!(feb.iter().any(|r| r.starts_with("Berlin:superseded:2026-02-01->2026-03-01")), "February Berlin closed by March: {feb:?}");
    assert!(mar.iter().any(|r| r.starts_with("Paris:superseded:2026-03-01->2026-04-01")), "March Paris closed by April: {mar:?}");
    assert!(apr.iter().any(|r| r.starts_with("Tokyo:active:2026-04-01->-")), "April Tokyo open and active: {apr:?}");
}

// ---------- Deterministic brute-force reference-model invariant suite ----------
//
// The reference resolver below is a deliberately naive, test-only
// implementation of the documented edge-composition truth table. Where
// production uses Tarjan SCC condensation, stratified topological passes
// and per-root bounded traversals, the reference uses synchronized
// greatest/least fixpoint iteration over plain boolean and three-valued
// equations — no shared code — so an implementation bug in either engine
// surfaces as a divergence. Simplifications, all documented and exact for
// the generated scenario matrix: the read as_of is always after every
// write, so a singleton slot's winner is the latest non-revoked write and
// equal-day different-value rivals at that latest day are temporally
// conflicted; depth/breadth budgets never bind because every graph is
// small; revoked facts are excluded from row-level comparison because
// evidence-dead rows have no reference-visible surface contract beyond
// their dependents' degradation.

