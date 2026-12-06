//! Owner-correction supersession: a scope-narrowing owner correction using
//! the default full supersession mode must retire its overbroad predecessor
//! on both scoped and unscoped reads (web-acceptance w6/w7/w9 regression).

use ganesh_core::citation::sha256_hex;
use ganesh_core::store::{eligible_revisions, Store};
use ganesh_core::types::ManifestEntry;

fn entry(revision: &str, scope: &str, supersedes: Option<&str>, mode: &str, text: &str) -> (ManifestEntry, Vec<u8>) {
    let bytes = text.as_bytes().to_vec();
    (
        ManifestEntry {
            article_id: "deployrules".to_string(),
            title: "Deploy rules".to_string(),
            pageid: 0,
            revision: revision.to_string(),
            revision_url: String::new(),
            publisher: "test".to_string(),
            url: String::new(),
            license: String::new(),
            license_url: String::new(),
            permission: String::new(),
            retrieved: String::new(),
            bytes: bytes.len() as u64,
            sha256: sha256_hex(&bytes),
            file: String::new(),
            family: String::new(),
            effective_from: None,
            effective_until: None,
            occurred_at: Some("2026-01-01T00:00:00Z".to_string()),
            author: "owner".to_string(),
            source_type: "document".to_string(),
            project: "alpha".to_string(),
            scope: scope.to_string(),
            authority: 1,
            supersedes: supersedes.map(|s| s.to_string()),
            supersede_mode: mode.to_string(),
            claim_key: "deploy-rules".to_string(),
            audience: String::new(),
            supports: vec![],
        },
        bytes,
    )
}

#[test]
fn full_supersession_retires_predecessor_on_scoped_and_unscoped_reads() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("t.db")).unwrap();

    let (e1, b1) = entry("deployrules-r1", "", None, "", "All deployments are automatic.\n\nDetails here.");
    store.import_snapshot(&e1, &b1).unwrap();
    // Owner narrows "all deployments" -> "staging only" with default full mode.
    let (e2, b2) = entry(
        "deployrules-r1-oc1",
        "staging",
        Some("deployrules-r1"),
        "full",
        "Deployments are automatic in staging only.\n\nDetails here.",
    );
    store.import_snapshot(&e2, &b2).unwrap();

    let projects = vec!["alpha".to_string()];
    let as_of = "2026-06-01T00:00:00Z";

    // Unscoped read: predecessor must be retired, correction eligible.
    let unscoped = eligible_revisions(&store, &projects, as_of, "").expect("eligible revisions");
    assert!(
        !unscoped.contains_key("deployrules-r1"),
        "full supersession must retire the predecessor on unscoped reads"
    );
    assert!(unscoped.contains_key("deployrules-r1-oc1"));

    // Scoped read matching the narrowed scope: same retirement.
    let scoped = eligible_revisions(&store, &projects, as_of, "staging").expect("eligible revisions");
    assert!(
        !scoped.contains_key("deployrules-r1"),
        "full supersession must retire the predecessor on scoped reads"
    );
    assert!(scoped.contains_key("deployrules-r1-oc1"));

    // Explicit partial mode preserves the predecessor on unscoped reads
    // (phase-1 semantics) — the opt-in escape hatch still works.
    let dir2 = tempfile::tempdir().unwrap();
    let mut store2 = Store::open(&dir2.path().join("t.db")).unwrap();
    store2.import_snapshot(&e1, &b1).unwrap();
    let (e3, b3) = entry(
        "deployrules-r1-oc1",
        "staging",
        Some("deployrules-r1"),
        "partial",
        "Deployments are automatic in staging only.\n\nDetails here.",
    );
    store2.import_snapshot(&e3, &b3).unwrap();
    let unscoped2 = eligible_revisions(&store2, &projects, as_of, "").expect("eligible revisions");
    assert!(
        unscoped2.contains_key("deployrules-r1"),
        "explicit partial mode keeps the predecessor on unscoped reads"
    );
}

// ---------------------------------------------------------------------------
// Support-invalidation semantics (fail-closed): a claim survives only while
// at least one of its supports itself survives in the eligible set.
// ---------------------------------------------------------------------------

fn entry_with_supports(
    revision: &str,
    scope: &str,
    supersedes: Option<&str>,
    mode: &str,
    text: &str,
    supports: Vec<&str>,
    effective_from: Option<&str>,
) -> (ManifestEntry, Vec<u8>) {
    let (mut e, b) = entry(revision, scope, supersedes, mode, text);
    e.supports = supports.iter().map(|s| s.to_string()).collect();
    e.effective_from = effective_from.map(|s| s.to_string());
    (e, b)
}

fn import(store: &mut Store, eb: (ManifestEntry, Vec<u8>)) {
    store.import_snapshot(&eb.0, &eb.1).unwrap();
}

#[test]
fn superseded_support_invalidates_dependent_claim() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("t.db")).unwrap();
    let projects = vec!["alpha".to_string()];
    let as_of = "2026-06-01T00:00:00Z";

    import(&mut store, entry_with_supports("sup1", "", None, "", "Evidence v1.", vec![], None));
    import(&mut store, entry_with_supports("claim", "", None, "", "Claim depending on sup1.", vec!["sup1"], None));

    // Baseline: claim eligible while sup1 survives.
    let elig = eligible_revisions(&store, &projects, as_of, "").expect("eligible revisions");
    assert!(elig.contains_key("claim"), "claim must be eligible while its support survives");
    assert!(elig.contains_key("sup1"));

    // sup1 fully superseded by sup2 — the claim does not link sup2, so its
    // only support is dead provenance and the claim must fall (fail closed).
    import(&mut store, entry_with_supports("sup2", "", Some("sup1"), "full", "Evidence v2 correcting v1.", vec![], None));
    let elig = eligible_revisions(&store, &projects, as_of, "").expect("eligible revisions");
    assert!(!elig.contains_key("sup1"), "superseded support must retire");
    assert!(elig.contains_key("sup2"));
    assert!(
        !elig.contains_key("claim"),
        "claim whose sole support is superseded must be invalidated (fail closed)"
    );
}

#[test]
fn support_invalidation_respects_historical_reads() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("t.db")).unwrap();
    let projects = vec!["alpha".to_string()];

    import(&mut store, entry_with_supports("sup1", "", None, "", "Evidence v1.", vec![], Some("2026-01-01")));
    import(&mut store, entry_with_supports("claim", "", None, "", "Claim depending on sup1.", vec!["sup1"], Some("2026-01-01")));
    // Correction of the support becomes effective 2026-06-01.
    import(&mut store, entry_with_supports("sup2", "", Some("sup1"), "full", "Evidence v2.", vec![], Some("2026-06-01")));

    // Historical read before the correction existed: sup1 survives, claim intact.
    let hist = eligible_revisions(&store, &projects, "2026-03-01", "").expect("eligible revisions");
    assert!(hist.contains_key("sup1") && hist.contains_key("claim"),
        "historical reads must still see the claim supported by the then-valid evidence");
    // Current read: sup1 superseded, claim invalidated.
    let now = eligible_revisions(&store, &projects, "2026-07-01", "").expect("eligible revisions");
    assert!(!now.contains_key("sup1") && !now.contains_key("claim") && now.contains_key("sup2"),
        "after the correction takes effect the dependent claim must fall");
}

#[test]
fn support_invalidation_cascades_through_chains() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("t.db")).unwrap();
    let projects = vec!["alpha".to_string()];
    let as_of = "2026-06-01T00:00:00Z";

    import(&mut store, entry_with_supports("sup1", "", None, "", "Base evidence.", vec![], None));
    import(&mut store, entry_with_supports("claimA", "", None, "", "Claim A on sup1.", vec!["sup1"], None));
    import(&mut store, entry_with_supports("claimB", "", None, "", "Claim B on claimA.", vec!["claimA"], None));

    let elig = eligible_revisions(&store, &projects, as_of, "").expect("eligible revisions");
    assert!(elig.contains_key("claimA") && elig.contains_key("claimB"), "chain intact before supersession");

    import(&mut store, entry_with_supports("sup2", "", Some("sup1"), "full", "Corrected evidence.", vec![], None));
    let elig = eligible_revisions(&store, &projects, as_of, "").expect("eligible revisions");
    assert!(!elig.contains_key("claimA"), "direct dependent must fall");
    assert!(!elig.contains_key("claimB"), "transitive dependent must fall via fixed-point cascade");
}

#[test]
fn partial_scoped_supersession_of_support_invalidates_only_in_scope() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("t.db")).unwrap();
    let projects = vec!["alpha".to_string()];
    let as_of = "2026-06-01T00:00:00Z";

    import(&mut store, entry_with_supports("sup1", "", None, "", "Evidence.", vec![], None));
    import(&mut store, entry_with_supports("claim", "", None, "", "Claim on sup1.", vec!["sup1"], None));
    // Partial scoped correction: sup1 superseded only within staging.
    import(&mut store, entry_with_supports("sup2", "staging", Some("sup1"), "partial", "Evidence corrected for staging.", vec![], None));

    let in_scope = eligible_revisions(&store, &projects, as_of, "staging").expect("eligible revisions");
    assert!(!in_scope.contains_key("sup1"), "support superseded inside staging");
    assert!(!in_scope.contains_key("claim"), "claim invalidated inside the superseded scope");

    let out_scope = eligible_revisions(&store, &projects, as_of, "production").expect("eligible revisions");
    assert!(out_scope.contains_key("sup1") && out_scope.contains_key("claim"),
        "outside the partial scope the support and claim survive");
}

#[test]
fn scope_matching_is_case_insensitive() {
    // A revision imported or written with a mixed-case scope ("Canary") must
    // still be recognized and applied by lowercase query scopes ("canary").
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("t.db")).unwrap();
    let projects = vec!["alpha".to_string()];
    let as_of = "2026-06-01T00:00:00Z";

    import(&mut store, entry("deployrules-r1", "", None, "", "All deployments automatic.\n\nDetails."));
    import(&mut store, entry("deployrules-r1-oc1", "Canary", Some("deployrules-r1"), "partial", "Canary deployments manual.\n\nDetails."));

    // Scoped read with the lowercase form: partial correction retires the
    // predecessor inside its scope regardless of stored casing.
    let scoped = eligible_revisions(&store, &projects, as_of, "canary").expect("eligible revisions");
    assert!(
        !scoped.contains_key("deployrules-r1"),
        "mixed-case scoped correction must retire predecessor for lowercase scoped reads"
    );
    assert!(scoped.contains_key("deployrules-r1-oc1"));

    // Out-of-scope reads keep the predecessor (partial semantics).
    let outscoped = eligible_revisions(&store, &projects, as_of, "production").expect("eligible revisions");
    assert!(outscoped.contains_key("deployrules-r1"));
}
