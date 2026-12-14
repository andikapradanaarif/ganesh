use super::*;

#[test]
fn facts_tags_column_migration_is_additive_for_existing_stores() {
    let (d, store) = test_store();
    let path = d.path().join("facts.db");
    drop(store);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute("ALTER TABLE facts DROP COLUMN tags", []).unwrap();
    }
    let store = Store::open(&path).unwrap();
    let cols: Vec<String> = {
        let mut stmt = store.conn.prepare("PRAGMA table_info(facts)").unwrap();
        stmt.query_map([], |row| row.get::<_, String>(1)).unwrap().map(|r| r.unwrap()).collect()
    };
    assert!(cols.iter().any(|c| c == "tags"), "additive migration missing tags column: {cols:?}");
}


#[test]
fn untagged_merge_into_legacy_tagged_fact_preserves_provenance() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("la", "legacy-a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("lb", "legacy-b", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pa, ta) = passage(&store, "la");
    let (pb, tb) = passage(&store, "lb");
    let mut fa = spec("legacy-a", "Paris", "single", "2026-01-01", vec![support(&pa, &ta, "Paris")]);
    fa.tags = vec!["legacy".into()];
    upsert_fact(&mut store, &fa).unwrap();
    // Simulate a pre-provenance store: the durable union exists but no
    // per-revision rows were ever recorded.
    store.conn.execute("DELETE FROM fact_revision_tags", []).unwrap();

    // An UNTAGGED duplicate merge must still backfill the legacy provenance
    // onto the pre-existing supports before adding its own.
    let fb = spec("legacy-b", "Paris", "single", "2026-01-01", vec![support(&pb, &tb, "Paris")]);
    assert_eq!(upsert_fact(&mut store, &fb).unwrap().status, "merged");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_revision_tags"), 1, "legacy tags must be materialized onto pre-existing supports");

    // Revoking the revision that contributed the tag withdraws it entirely:
    // the surviving revision contributed no tags, so the read projection is
    // empty rather than the legacy durable union.
    revoke(&store, "la", "alpha").unwrap();
    let out = search_facts(&store, &projects(), "Alice lives_in", "2026-02-01", "", false, 5).unwrap();
    assert_eq!(out.facts.len(), 1);
    assert_eq!(out.facts[0].tags, Vec::<String>::new(), "surviving untagged revision must not inherit the revoked tag: {out:?}");
}


#[test]
fn legacy_fact_without_assertion_rows_uses_the_unchanged_fallback_path() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("l1", "cities", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "l1");
    upsert_fact(&mut store, &spec("k-legacy", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    // Simulate a pre-M3.6-C database: no assertion evidence exists at all.
    store.conn.execute("DELETE FROM fact_support_groups", []).unwrap();
    store.conn.execute("DELETE FROM fact_assertions", []).unwrap();
    let hits = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(hits.status, "ok");
    assert_eq!(hits.facts.len(), 1);
    assert_eq!(hits.facts[0].object, "Paris");
    assert_eq!(hits.facts[0].citations.len(), 1);
    // Revoking the support revision withdraws the legacy fact exactly as before.
    revoke(&store, "l1", "alpha").unwrap();
    let hits = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(hits.status, "insufficient_context");
}


#[test]
fn first_merge_into_legacy_fact_backfills_legacy_assertion_preserving_evidence() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("bl1", "cities", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("bl2", "cities", "alpha", "2026-01-02"), "Alice lives in Paris.");
    let (p1, t1) = passage(&store, "bl1");
    let (p2, t2) = passage(&store, "bl2");
    upsert_fact(&mut store, &spec("k-bl1", "Paris", "single", "2026-01-01", vec![support(&p1, &t1, "Alice lives in Paris")])).unwrap();
    // Simulate a pre-upgrade write, then merge post-upgrade evidence in.
    store.conn.execute("DELETE FROM fact_support_groups", []).unwrap();
    store.conn.execute("DELETE FROM fact_assertions", []).unwrap();
    let receipt = upsert_fact(&mut store, &spec("k-bl2", "Paris", "single", "2026-01-02", vec![support(&p2, &t2, "Alice lives in Paris")])).unwrap();
    assert_eq!(receipt.status, "merged");
    let assertions: i64 = count(&store, "SELECT COUNT(*) FROM fact_assertions");
    assert_eq!(assertions, 2, "legacy assertion backfilled + incoming write asserted");
    // Both evidence revisions back the visible belief: the legacy assertion
    // preserves the original support exactly.
    let hits = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(hits.facts.len(), 1);
    assert_eq!(hits.facts[0].citations.len(), 2, "both revisions cite through their assertions: {:?}", hits.facts[0].citations);
    // Revoking the ORIGINAL revision only withdraws its own evidence.
    revoke(&store, "bl1", "alpha").unwrap();
    let hits = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(hits.facts.len(), 1, "surviving assertion keeps the belief visible");
    assert_eq!(hits.facts[0].citations.len(), 1);
}

// ---------- Commit 2: bounded dependency edges & stale-premise interception ----------


/// C4(b): a legacy pre-M3.6-C fact (zero assertion rows) and a new
/// assertion-carrying fact in the same singleton slot project the correct
/// winner at every as_of — legacy history is never collapsed by the
/// assertion layer.
#[test]
fn mixed_legacy_and_assertion_singleton_slot_preserves_history() {
    let (_d, mut store) = test_store();
    write_grounded(&mut store, "ml1", "kml1", "Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");

    // Strip the assertion layer off the first fact: exactly the durable
    // shape of a pre-M3.6-C store (fact_supports rows remain).
    let legacy_id: String = store.conn.query_row(
        "SELECT fact_id FROM facts WHERE object_text = 'Paris'", [], |r| r.get(0)).unwrap();
    store.conn.execute(
        "DELETE FROM fact_support_groups WHERE assertion_id IN (SELECT assertion_id FROM fact_assertions WHERE fact_id = ?1)",
        params![legacy_id]).unwrap();
    store.conn.execute("DELETE FROM fact_assertions WHERE fact_id = ?1", params![legacy_id]).unwrap();
    assert_eq!(count(&store, &format!("SELECT COUNT(*) FROM fact_assertions WHERE fact_id = '{legacy_id}'")), 0);

    write_grounded(&mut store, "ml2", "kml2", "Alice", "lives_in", "Berlin", "single", "2026-02-01", "2026-02-01");

    // January as_of: the legacy fact is the visible as_of winner — the
    // pre-fix bug collapsed it entirely (invisible at EVERY as_of). Its
    // display status is chain-level superseded, exactly like write-time
    // rows; what matters is that January reads return PARIS.
    let rows = fact_statuses(&store, "Alice", "2026-01-15", false);
    assert!(rows.iter().any(|(o, _)| o == "Paris"), "legacy paris visible in january: {rows:?}");
    assert!(!rows.iter().any(|(o, _)| o == "Berlin"), "berlin not yet valid: {rows:?}");

    // February as_of: the assertion-carrying fact supersedes it.
    let rows = fact_statuses(&store, "Alice", "2026-02-15", false);
    assert!(rows.iter().any(|(o, s)| o == "Berlin" && s == "active"), "berlin active in february: {rows:?}");
    assert!(!rows.iter().any(|(o, s)| o == "Paris" && s == "active"), "paris not active in february: {rows:?}");

    // January 1 exactly: boundary belongs to Paris.
    let rows = fact_statuses(&store, "Alice", "2026-01-01", false);
    assert!(rows.iter().any(|(o, _)| o == "Paris"), "boundary belongs to paris: {rows:?}");
}


/// N1: revision-preserving legacy assertion backfill. A provenance-era fact
/// carrying per-revision tags whose assertion rows were stripped (the legacy
/// migration shape) must synthesize per-revision backfill assertions on the
/// first assertion-carrying merge — never one union assertion — so a revoked
/// revision's tags can never resurrect onto surviving evidence.
#[test]
fn legacy_backfill_preserves_per_revision_tags_without_resurrection() {
    let (dir, mut store) = test_store();
    imp(&mut store, entry("n1-reva", "a", "alpha", "2026-01-01"), "User jazz alpha.");
    let (pid_a, ptext_a) = passage(&store, "n1-reva");
    imp(&mut store, entry("n1-revb", "a", "alpha", "2026-01-02"), "User jazz beta.");
    let (pid_b, ptext_b) = passage(&store, "n1-revb");
    imp(&mut store, entry("n1-revc", "a", "alpha", "2026-01-03"), "User jazz gamma.");
    let (pid_c, ptext_c) = passage(&store, "n1-revc");
    imp(&mut store, entry("n1-revd", "a", "alpha", "2026-01-04"), "User jazz delta.");
    let (pid_d, ptext_d) = passage(&store, "n1-revd");

    let mut fa = spec_full("n1a", "User", "likes", "jazz", "multi", "2026-01-01", vec![support(&pid_a, &ptext_a, "User jazz")]);
    fa.tags = vec!["music".into()];
    let fid = upsert_fact(&mut store, &fa).unwrap().fact_id;
    let mut fb = spec_full("n1b", "User", "likes", "jazz", "multi", "2026-01-01", vec![support(&pid_b, &ptext_b, "User jazz")]);
    fb.tags = vec!["sports".into()];
    assert_eq!(upsert_fact(&mut store, &fb).unwrap().status, "merged");
    // Provenance rows exist per revision; durable union is both tags.
    let rev_tag_count: i64 = store.conn.query_row(
        "SELECT COUNT(*) FROM fact_revision_tags WHERE fact_id = ?1", [&fid], |r| r.get(0)).unwrap();
    assert_eq!(rev_tag_count, 2, "revA music + revB sports: {rev_tag_count}");

    // Strip assertions: the legacy migration shape — provenance rows and
    // durable fact_supports survive, assertion rows never existed.
    store.conn.execute("DELETE FROM fact_support_groups WHERE assertion_id IN (SELECT assertion_id FROM fact_assertions WHERE fact_id = ?1)", [&fid]).unwrap();
    store.conn.execute("DELETE FROM fact_assertions WHERE fact_id = ?1", [&fid]).unwrap();

    // Revoke the sports revision: even before any merge the read path must
    // show only the surviving revision's tags.
    revoke(&store, "n1-revb", "alpha").unwrap();
    let visible_tags = |store: &Store| -> Vec<String> {
        let out = search_facts(store, &projects(), "jazz", "2026-02-01", "", false, 10).unwrap();
        out.facts.iter().find(|h| h.fact_id == fid).map(|h| h.tags.clone()).unwrap_or_default()
    };
    assert_eq!(visible_tags(&store), vec!["music"], "post-revoke legacy read");

    // Untagged merge: triggers the legacy backfill. The union [music, sports]
    // must NOT graft onto one synthetic assertion — per-revision backfill
    // keeps sports inside the revoked revision's assertion only.
    let fc = spec_full("n1c", "User", "likes", "jazz", "multi", "2026-01-01", vec![support(&pid_c, &ptext_c, "User jazz")]);
    assert_eq!(upsert_fact(&mut store, &fc).unwrap().status, "merged");
    assert_eq!(visible_tags(&store), vec!["music"], "zero sports resurrection after untagged merge");

    // Per-revision backfill assertions exist in the durable shape.
    let assertion_count: i64 = store.conn.query_row(
        "SELECT COUNT(*) FROM fact_assertions WHERE fact_id = ?1", [&fid], |r| r.get(0)).unwrap();
    assert_eq!(assertion_count, 3, "revA backfill + revB backfill + incoming: {assertion_count}");

    // Profile agreement.
    let prof = crate::facts::profile::build_entity_profiles(&store, &projects(), "User", "2026-02-01", "", false, 80).unwrap();
    let profile_tags: Vec<String> = prof.entity_profiles.iter()
        .flat_map(|e| e.categories.iter())
        .flat_map(|c| c.items.iter())
        .filter(|item| item.fact_id == fid)
        .flat_map(|item| item.tags.clone())
        .collect();
    assert_eq!(profile_tags, vec!["music"], "profile agrees: {profile_tags:?}");

    // Restart and rebuild_index: the projection stays exact.
    let db = dir.path().join("facts.db");
    drop(store);
    let mut store = Store::open(&db).unwrap();
    assert_eq!(visible_tags(&store), vec!["music"], "post-restart");
    store.rebuild_index().unwrap();
    assert_eq!(visible_tags(&store), vec!["music"], "post-rebuild");

    // Tagged incoming merge: art joins music, sports never returns.
    let mut fd = spec_full("n1d", "User", "likes", "jazz", "multi", "2026-01-01", vec![support(&pid_d, &ptext_d, "User jazz")]);
    fd.tags = vec!["art".into()];
    assert_eq!(upsert_fact(&mut store, &fd).unwrap().status, "merged");
    assert_eq!(visible_tags(&store), vec!["art", "music"], "tagged merge union without resurrection");
}

/// Reopening regression: a legacy assertion-free singleton durably closed
/// (and tier-archived) by a newer assertion-backed singleton in the same
/// slot must flip back to `staleness_tier == "hot"` when revocation of the
/// newer revision reopens its interval in projection — the row participates
/// in the recomputed singleton slot through the legacy fallback, so tier
/// reconciliation must cover it even though it carries no assertion rows.
#[test]
fn legacy_singleton_reopened_by_revocation_reconciles_back_to_hot() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ro1", "cities", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("ro2", "cities", "alpha", "2026-02-01"), "Alice lives in Berlin.");
    let (p1, t1) = passage(&store, "ro1");
    let (p2, t2) = passage(&store, "ro2");
    // Legacy singleton written in January, assertions stripped to the
    // pre-M3.6-C durable shape.
    let legacy_id = upsert_fact(&mut store, &spec("ro-legacy", "Paris", "single", "2026-01-01",
        vec![support(&p1, &t1, "Paris")])).unwrap().fact_id;
    store.conn.execute(
        "DELETE FROM fact_support_groups WHERE assertion_id IN (SELECT assertion_id FROM fact_assertions WHERE fact_id = ?1)",
        params![legacy_id]).unwrap();
    store.conn.execute("DELETE FROM fact_assertions WHERE fact_id = ?1", params![legacy_id]).unwrap();
    // The newer assertion-backed singleton closes the legacy row durably:
    // write-time supersession sets valid_until AND archives the tier.
    upsert_fact(&mut store, &spec("ro-newer", "Berlin", "single", "2026-02-01",
        vec![support(&p2, &t2, "Berlin")])).unwrap();
    let (closed_until, closed_tier): (Option<String>, String) = store.conn.query_row(
        "SELECT valid_until, staleness_tier FROM facts WHERE fact_id = ?1", params![legacy_id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert!(closed_until.is_some(), "newer singleton durably closes the legacy row: {closed_until:?}");
    assert_eq!(closed_tier, "archived", "write-time closing archives the legacy tier");

    // Revoking the newer revision reopens the legacy interval in projection.
    revoke(&store, "ro2", "alpha").unwrap();

    // Default non-archived search returns the reopened legacy singleton.
    let out = search_facts(&store, &projects(), "Alice lives_in", "2026-03-01", "", false, 10).unwrap();
    assert_eq!(out.status, "ok", "reopened legacy singleton is visible: {out:?}");
    assert!(out.facts.iter().any(|h| h.object == "Paris" && h.fact_id == legacy_id),
        "legacy Paris row surfaces by default: {:?}", out.facts.iter().map(|h| (&h.object, &h.status)).collect::<Vec<_>>());
    // The tier reconciled back to hot inside the resolution: an archived row
    // would have been invisible to the default read above — prove the
    // mechanism directly through the resolved belief rows.
    let eligible = crate::store::eligible_revisions(&store, &projects(), "2026-03-01", "").unwrap();
    let as_of_epoch = unix_seconds_from_iso("2026-03-01").unwrap();
    let mut facts = crate::facts::query::load_all_facts(&store).unwrap();
    let snapshot = crate::facts::truth::EdgeSnapshot::load(&store).unwrap();
    let truth = crate::facts::truth::resolve_truth(&store, &mut facts, &eligible, as_of_epoch, "", &snapshot).unwrap();
    let legacy_row = facts.iter().find(|f| f.fact_id == legacy_id).expect("legacy row present");
    assert_eq!(legacy_row.staleness_tier, "hot", "reopened legacy singleton reconciles back to hot");
    assert!(legacy_row.valid_until_epoch.is_none(), "interval reopened");
    assert!(truth.beliefs.iter().any(|b| facts[b.fact_idx].fact_id == legacy_id), "reopened row resolves as a visible belief");

    // Entity profiles (default non-archived) surface it as well.
    let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "Where does Alice live?", "2026-03-01", "", false, 80).unwrap();
    assert_eq!(profiles.status, "ok");
    let rendered = serde_json::to_string(&profiles).unwrap_or_default();
    assert!(rendered.contains("Paris"), "profile surfaces the reopened legacy belief: {rendered}");
}
