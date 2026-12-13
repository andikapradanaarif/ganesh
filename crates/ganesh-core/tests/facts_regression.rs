use ganesh_core::facts::{
    archive_stale_facts, search_facts, sha256_span_prefix, upsert_fact, FactSupportInput,
    FactWriteSpec, StalenessPolicy,
};
use ganesh_core::store::{revision_passages, revoke, Store};
use ganesh_core::types::ManifestEntry;

fn entry(revision: &str, article: &str, project: &str, occurred_at: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(), title: article.into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some(occurred_at.into()),
        author: "a".into(), source_type: "rfc".into(), project: project.into(),
        scope: String::new(), authority: 0, supersedes: None, supersede_mode: String::new(),
        claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn imp(store: &mut Store, mut e: ManifestEntry, text: &str) {
    e.sha256 = ganesh_core::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
}

fn test_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("facts.db")).unwrap();
    (dir, store)
}

fn passage(store: &Store, revision: &str) -> (String, String) {
    let rows = revision_passages(store, revision);
    let row = rows.first().unwrap();
    (row.0.clone(), row.2.clone())
}

fn support(passage_id: &str, text: &str, needle: &str) -> FactSupportInput {
    let start = text.find(needle).unwrap();
    let end = start + needle.len();
    FactSupportInput {
        passage_id: passage_id.into(),
        span_start: start,
        span_end: end,
        span_digest: sha256_span_prefix(&text.as_bytes()[start..end]),
    }
}

fn spec(key: &str, object: &str, cardinality: &str, valid_from: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec!["Al".into()], entity_kind: "person".into(),
        predicate: "lives_in".into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: cardinality.into(),
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(), supports,
        support_groups: vec![],
    }
}

#[test]
fn cross_project_local_entity_collision_does_not_hide_shared_fact() {
    let (_d, mut store) = test_store();
    let mut shared = entry("shared-r", "shared", "alpha", "2026-01-01");
    shared.audience = "beta".into();
    imp(&mut store, shared, "Alice lives in Paris.");
    let (pa, ta) = passage(&store, "shared-r");
    upsert_fact(&mut store, &spec("shared-fact", "Paris", "single", "2026-01-01", vec![support(&pa, &ta, "Alice lives in Paris")])).unwrap();

    imp(&mut store, entry("beta-r", "beta-local", "beta", "2026-01-01"), "Alice likes coffee.");
    let (pb, tb) = passage(&store, "beta-r");
    let mut local = spec("beta-local-fact", "coffee", "multi", "2026-01-01", vec![support(&pb, &tb, "Alice likes coffee")]);
    local.project = "beta".into();
    local.predicate = "likes".into();
    upsert_fact(&mut store, &local).unwrap();

    let beta = vec!["beta".to_string()];
    let out = search_facts(&store, &beta, "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert!(out.facts.iter().any(|f| f.object == "Paris"), "shared alpha fact hidden by beta-local Alice entity: {out:?}");
}

#[test]
fn rfc_valid_from_uses_date_effective_windows_correctly() {
    let (_d, mut store) = test_store();
    let mut e = entry("rfc-r", "rfc", "alpha", "2026-01-01");
    e.effective_until = Some("2026-01-01".into());
    imp(&mut store, e, "Alice lives in Paris.");
    let (pid, text) = passage(&store, "rfc-r");
    let f = spec("rfc-valid", "Paris", "single", "2026-01-01T12:00:00Z", vec![support(&pid, &text, "Alice lives in Paris")]);
    assert!(upsert_fact(&mut store, &f).is_ok(), "same-day RFC valid_from must not be after an inclusive YYYY-MM-DD effective_until");
}

#[test]
fn equal_time_scoped_correction_wins_inside_scope() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("eq-scope", "eq-scope", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "eq-scope");
    upsert_fact(&mut store, &spec("eq-base", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let mut correction = spec("eq-prod", "Berlin", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Berlin")]);
    correction.scope = "prod".into();
    upsert_fact(&mut store, &correction).unwrap();
    let prod = search_facts(&store, &["alpha".to_string()], "Alice lives_in", "2026-01-15", "prod", false, 10).unwrap();
    assert_eq!(prod.facts.len(), 1, "equal-time scoped correction must be the sole prod answer: {prod:?}");
    assert_eq!(prod.facts[0].object, "Berlin");
}

#[test]
fn archived_scoped_correction_does_not_resurrect_stale_base() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("arch-scope", "arch-scope", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "arch-scope");
    upsert_fact(&mut store, &spec("arch-base", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let mut correction = spec("arch-prod", "Berlin", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Berlin")]);
    correction.scope = "prod".into();
    upsert_fact(&mut store, &correction).unwrap();

    archive_stale_facts(&store, &StalenessPolicy { as_of: "2035-01-01".into(), stale_after_days: 1 }).unwrap();
    // A later duplicate reconfirmation of the base write makes only the base hot again.
    let duplicate = spec("arch-base-reconfirm", "Paris", "single", "2026-03-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    assert_eq!(upsert_fact(&mut store, &duplicate).unwrap().status, "merged");

    let prod = search_facts(&store, &["alpha".to_string()], "Alice lives_in", "2026-03-15", "prod", false, 10).unwrap();
    assert_ne!(prod.facts.first().map(|f| f.object.as_str()), Some("Paris"), "archived prod correction was bypassed and the stale base resurrected: {prod:?}");
}

#[test]
fn scoped_overlay_does_not_depend_on_query_recall() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("recall-scope", "recall-scope", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "recall-scope");
    upsert_fact(&mut store, &spec("recall-base", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let mut correction = spec("recall-prod", "Berlin", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Berlin")]);
    correction.scope = "prod".into();
    upsert_fact(&mut store, &correction).unwrap();
    let prod = search_facts(&store, &["alpha".to_string()], "Paris", "2026-02-15", "prod", false, 10).unwrap();
    assert_ne!(prod.facts.first().map(|f| f.object.as_str()), Some("Paris"), "non-recalled prod correction failed to overlay the base: {prod:?}");
}

#[test]
fn conflict_detection_does_not_depend_on_query_recall() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("recall-conf", "recall-conf", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "recall-conf");
    upsert_fact(&mut store, &spec("recall-c1", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    upsert_fact(&mut store, &spec("recall-c2", "Berlin", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Berlin")])).unwrap();
    let out = search_facts(&store, &["alpha".to_string()], "Paris", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.status, "conflicting_evidence", "non-recalled conflict mate was invisible to status: {out:?}");
}

#[test]
fn late_duplicate_merges_support_into_closed_historical_canonical_fact() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("paris-r1", "paris-one", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("berlin-r", "berlin", "alpha", "2026-02-01"), "Alice lives in Berlin.");
    imp(&mut store, entry("paris-r2", "paris-two", "alpha", "2026-01-01"), "Independent evidence: Alice lives in Paris.");

    let (p1, t1) = passage(&store, "paris-r1");
    let (pb, tb) = passage(&store, "berlin-r");
    let (p2, t2) = passage(&store, "paris-r2");
    let first = upsert_fact(
        &mut store,
        &spec("paris-original", "Paris", "single", "2026-01-01", vec![support(&p1, &t1, "Alice lives in Paris")]),
    ).unwrap();
    upsert_fact(
        &mut store,
        &spec("berlin-correction", "Berlin", "single", "2026-02-01", vec![support(&pb, &tb, "Alice lives in Berlin")]),
    ).unwrap();

    let late = upsert_fact(
        &mut store,
        &spec("paris-independent-late", "Paris", "single", "2026-01-01", vec![support(&p2, &t2, "Alice lives in Paris")]),
    ).unwrap();
    assert_eq!(late.status, "merged", "late same-time duplicate must not create a zero-length duplicate row");
    assert_eq!(late.fact_id, first.fact_id);

    let caller = ["alpha".to_string()];
    let historical = search_facts(&store, &caller, "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    let paris = historical.facts.iter().find(|f| f.object == "Paris").expect("historical Paris fact");
    assert_eq!(paris.citations.len(), 2, "independent late support must reinforce the canonical historical fact: {historical:?}");

    revoke(&store, "paris-r1", "alpha").unwrap();
    let after_revoke = search_facts(&store, &caller, "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    let paris = after_revoke.facts.iter().find(|f| f.object == "Paris").expect("independent support must keep historical fact visible");
    assert_eq!(paris.citations.len(), 1, "revoking one support must leave the independent support: {after_revoke:?}");
}

#[test]
fn same_time_duplicate_does_not_attach_to_later_reinstated_value() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("cycle-p1", "cycle-p1", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("cycle-b", "cycle-b", "alpha", "2026-02-01"), "Alice lives in Berlin.");
    imp(&mut store, entry("cycle-p3", "cycle-p3", "alpha", "2026-03-01"), "Alice lives in Paris again.");
    imp(&mut store, entry("cycle-p1-late", "cycle-p1-late", "alpha", "2026-01-01"), "Independent evidence: Alice lives in Paris.");

    let (p1, t1) = passage(&store, "cycle-p1");
    let (pb, tb) = passage(&store, "cycle-b");
    let (p3, t3) = passage(&store, "cycle-p3");
    let (pl, tl) = passage(&store, "cycle-p1-late");
    let january = upsert_fact(&mut store, &spec("cycle-jan", "Paris", "single", "2026-01-01", vec![support(&p1, &t1, "Alice lives in Paris")])).unwrap();
    upsert_fact(&mut store, &spec("cycle-feb", "Berlin", "single", "2026-02-01", vec![support(&pb, &tb, "Alice lives in Berlin")])).unwrap();
    let march = upsert_fact(&mut store, &spec("cycle-mar", "Paris", "single", "2026-03-01", vec![support(&p3, &t3, "Alice lives in Paris again")])).unwrap();
    assert_ne!(january.fact_id, march.fact_id);

    let late = upsert_fact(&mut store, &spec("cycle-jan-late", "Paris", "single", "2026-01-01", vec![support(&pl, &tl, "Alice lives in Paris")])).unwrap();
    assert_eq!(late.status, "merged");
    assert_eq!(late.fact_id, january.fact_id, "January evidence must not reinforce the distinct March Paris interval");

    let caller = ["alpha".to_string()];
    let jan = search_facts(&store, &caller, "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(jan.facts.iter().find(|f| f.fact_id == january.fact_id).unwrap().citations.len(), 2);
    let mar = search_facts(&store, &caller, "Alice lives_in", "2026-03-15", "", false, 10).unwrap();
    assert_eq!(mar.facts.iter().find(|f| f.fact_id == march.fact_id).unwrap().citations.len(), 1);
}

#[test]
fn cross_project_alias_collision_does_not_hide_shared_fact() {
    let (_d, mut store) = test_store();
    let mut shared = entry("alias-shared-r", "alias-shared", "alpha", "2026-01-01");
    shared.audience = "beta".into();
    imp(&mut store, shared, "Alice lives in Paris.");
    let (pa, ta) = passage(&store, "alias-shared-r");
    upsert_fact(&mut store, &spec("alias-shared-fact", "Paris", "single", "2026-01-01", vec![support(&pa, &ta, "Alice lives in Paris")])).unwrap();

    imp(&mut store, entry("alias-beta-r", "alias-beta-local", "beta", "2026-01-01"), "Alice likes coffee.");
    let (pb, tb) = passage(&store, "alias-beta-r");
    let mut local = spec("alias-beta-local-fact", "coffee", "multi", "2026-01-01", vec![support(&pb, &tb, "Alice likes coffee")]);
    local.project = "beta".into();
    local.predicate = "likes".into();
    upsert_fact(&mut store, &local).unwrap();

    let beta = vec!["beta".to_string()];
    let out = search_facts(&store, &beta, "Al lives_in", "2026-01-15", "", false, 10).unwrap();
    assert!(out.facts.iter().any(|f| f.object == "Paris"), "shared alpha fact hidden by beta-local Al alias: {out:?}");
}
