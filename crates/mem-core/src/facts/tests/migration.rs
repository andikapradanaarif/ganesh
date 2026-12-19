use super::*;

/// Tag provenance isolation across revisions (v1 invariant): two revisions
/// carrying DIFFERENT tags merge into one multi-valued fact; revoking one
/// revision withdraws exactly its own tags from the visible projection while
/// the surviving revision's tags remain — never the durable union, never
/// resurrection.
#[test]
fn tag_provenance_isolation_across_revisions() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ta-reva", "a", "alpha", "2026-01-01"), "User jazz alpha.");
    let (pid_a, ptext_a) = passage(&store, "ta-reva");
    imp(&mut store, entry("ta-revb", "a", "alpha", "2026-01-02"), "User jazz beta.");
    let (pid_b, ptext_b) = passage(&store, "ta-revb");

    let mut fa = spec_full("ta1", "User", "likes", "jazz", "multi", "2026-01-01", vec![support(&pid_a, &ptext_a, "User jazz")]);
    fa.tags = vec!["music".into()];
    let fid = upsert_fact(&mut store, &fa).unwrap().fact_id;
    let mut fb = spec_full("ta2", "User", "likes", "jazz", "multi", "2026-01-01", vec![support(&pid_b, &ptext_b, "User jazz")]);
    fb.tags = vec!["sports".into()];
    assert_eq!(upsert_fact(&mut store, &fb).unwrap().status, "merged");

    let visible_tags = |store: &Store| -> Vec<String> {
        let out = search_facts(store, &projects(), "jazz", "2026-02-01", "", false, 10).unwrap();
        out.facts.iter().find(|h| h.fact_id == fid).map(|h| h.tags.clone()).unwrap_or_default()
    };
    assert_eq!(visible_tags(&store), vec!["music", "sports"], "both revisions contribute their tags pre-revoke");

    revoke(&store, "ta-revb", "alpha").unwrap();
    assert_eq!(visible_tags(&store), vec!["music"], "revoked revision's tags withdraw exactly");

    // Profile agreement with the search projection.
    let prof = crate::facts::profile::build_entity_profiles(&store, &projects(), "User", "2026-02-01", "", false, 80).unwrap();
    let profile_tags: Vec<String> = prof.entity_profiles.iter()
        .flat_map(|e| e.categories.iter())
        .flat_map(|c| c.items.iter())
        .filter(|item| item.fact_id == fid)
        .flat_map(|item| item.tags.clone())
        .collect();
    assert_eq!(profile_tags, vec!["music"], "profile agrees: {profile_tags:?}");
}

/// Reopening regression (v1 invariant): an assertion-backed singleton
/// durably closed (and tier-archived) by a newer assertion-backed singleton
/// in the same slot must flip back to `staleness_tier == "hot"` when
/// revocation of the newer revision reopens its interval in projection.
#[test]
fn singleton_reopened_by_revocation_reconciles_back_to_hot() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ro1", "cities", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("ro2", "cities", "alpha", "2026-02-01"), "Alice lives in Berlin.");
    let (p1, t1) = passage(&store, "ro1");
    let (p2, t2) = passage(&store, "ro2");
    let older_id = upsert_fact(&mut store, &spec("ro-older", "Paris", "single", "2026-01-01",
        vec![support(&p1, &t1, "Paris")])).unwrap().fact_id;
    // The newer assertion-backed singleton closes the older row durably:
    // write-time supersession sets valid_until AND archives the tier.
    upsert_fact(&mut store, &spec("ro-newer", "Berlin", "single", "2026-02-01",
        vec![support(&p2, &t2, "Berlin")])).unwrap();
    let (closed_until, closed_tier): (Option<String>, String) = store.conn.query_row(
        "SELECT valid_until, staleness_tier FROM facts WHERE fact_id = ?1", params![older_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!(closed_until.is_some(), "newer singleton durably closes the older row: {closed_until:?}");
    assert_eq!(closed_tier, "archived", "write-time closing archives the older tier");

    // Revoking the newer revision reopens the older interval in projection.
    revoke(&store, "ro2", "alpha").unwrap();

    // Default non-archived search returns the reopened singleton.
    let out = search_facts(&store, &projects(), "Alice lives_in", "2026-03-01", "", false, 10).unwrap();
    assert_eq!(out.status, "ok", "reopened singleton is visible: {out:?}");
    assert!(out.facts.iter().any(|h| h.object == "Paris" && h.fact_id == older_id),
        "Paris row surfaces by default: {:?}", out.facts.iter().map(|h| (&h.object, &h.status)).collect::<Vec<_>>());
    // The tier reconciled back to hot inside the resolution: an archived row
    // would have been invisible to the default read above — prove the
    // mechanism directly through the resolved belief rows.
    let eligible = crate::store::eligible_revisions(&store, &projects(), "2026-03-01", "").unwrap();
    let as_of_epoch = unix_seconds_from_iso("2026-03-01").unwrap();
    let mut facts = crate::facts::query::load_all_facts(&store).unwrap();
    let snapshot = crate::facts::truth::EdgeSnapshot::load(&store).unwrap();
    let truth = crate::facts::truth::resolve_truth(&store, &mut facts, &eligible, as_of_epoch, "", &snapshot).unwrap();
    let older_row = facts.iter().find(|f| f.fact_id == older_id).expect("older row present");
    assert_eq!(older_row.staleness_tier, "hot", "reopened singleton reconciles back to hot");
    assert!(older_row.valid_until_epoch.is_none(), "interval reopened");
    assert!(truth.beliefs.iter().any(|b| facts[b.fact_idx].fact_id == older_id), "reopened row resolves as a visible belief");

    // Entity profiles (default non-archived) surface it as well.
    let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "Where does Alice live?", "2026-03-01", "", false, 80).unwrap();
    assert_eq!(profiles.status, "ok");
    let rendered = serde_json::to_string(&profiles).unwrap_or_default();
    assert!(rendered.contains("Paris"), "profile surfaces the reopened belief: {rendered}");
}
