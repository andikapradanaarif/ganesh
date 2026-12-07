use super::*;
use crate::store::{citation_token_for_revision, delete_revision, revoke, Store};
use crate::types::ManifestEntry;
use rusqlite::params;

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
    e.sha256 = crate::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn test_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("facts.db")).unwrap();
    (dir, store)
}

fn projects() -> Vec<String> {
    vec!["alpha".to_string()]
}

fn passage(store: &Store, revision: &str) -> (String, String) {
    store.conn.query_row(
        "SELECT id, text FROM passages WHERE revision = ?1 ORDER BY seq LIMIT 1",
        params![revision],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap()
}

fn support(passage_id: &str, text: &str, needle: &str) -> FactSupportInput {
    let start = text.find(needle).expect("needle in passage");
    let end = start + needle.len();
    FactSupportInput {
        passage_id: passage_id.to_string(),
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
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "test".into(), supports,
    }
}

fn count(store: &Store, sql: &str) -> i64 {
    store.conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn grounded_write_read_and_idempotency_are_exact() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "r1");
    let s = support(&pid, &text, "Alice lives in Paris");
    let f = spec("k1", "Paris", "single", "2026-01-01", vec![s]);
    let first = upsert_fact(&mut store, &f).unwrap();
    assert_eq!(first.status, "inserted");
    let repeat = upsert_fact(&mut store, &f).unwrap();
    assert_eq!(repeat.status, "already_present");
    assert_eq!(repeat.fact_id, first.fact_id);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1);
    let mut mismatched = f.clone();
    mismatched.object_text = "London".into();
    assert!(matches!(upsert_fact(&mut store, &mismatched), Err(StoreError::InvalidFact { .. })));
    let out = search_facts(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.status, "ok");
    assert_eq!(out.facts.len(), 1);
    assert_eq!(out.facts[0].object, "Paris");
    assert_eq!(out.facts[0].citations.len(), 1);

    let mut bad = f.clone();
    bad.idempotency_key = "bad-digest".into();
    bad.supports[0].span_digest = "0".repeat(SPAN_DIGEST_HEX_LEN);
    let err = upsert_fact(&mut store, &bad).unwrap_err();
    assert!(matches!(err, StoreError::InvalidFact { .. }));
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1, "failed write must roll back");
}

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
fn multi_slots_accumulate_and_duplicates_fold() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice visited Paris. Alice visited Rome. Alice visited Paris.");
    imp(&mut store, entry("r2", "b", "alpha", "2026-01-02"), "Alice visited Paris again.");
    let (p1, t1) = passage(&store, "r1");
    let (p2, t2) = passage(&store, "r2");
    let mut first = spec("visit-paris", "Paris", "multi", "2026-01-01", vec![support(&p1, &t1, "Alice visited Paris")]);
    first.predicate = "visited_place".into();
    let mut second = spec("visit-rome", "Rome", "multi", "2026-01-01", vec![support(&p1, &t1, "Alice visited Rome")]);
    second.predicate = "visited_place".into();
    let mut repeat = spec("visit-paris-repeat", "Paris", "multi", "2026-01-02", vec![support(&p2, &t2, "Alice visited Paris")]);
    repeat.predicate = "visited_place".into();
    let a = upsert_fact(&mut store, &first).unwrap();
    upsert_fact(&mut store, &second).unwrap();
    let folded = upsert_fact(&mut store, &repeat).unwrap();
    assert_eq!(folded.status, "merged");
    assert_eq!(folded.fact_id, a.fact_id);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 2);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_supports"), 3);
    let out = search_facts(&store, &projects(), "Alice visited_place", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.status, "ok");
    assert_eq!(out.facts.len(), 2);
    assert!(out.facts.iter().all(|f| f.status == "active"));
}

#[test]
fn numeric_object_identity_is_not_folded_by_dense_similarity() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rn", "n", "alpha", "2026-01-01"), "Alice attended event event-0001. Alice attended event event-0049.");
    let (pid, text) = passage(&store, "rn");
    for (key, object) in [("event-1", "event-0001"), ("event-49", "event-0049")] {
        let mut sp = spec(key, object, "multi", "2026-01-01", vec![support(&pid, &text, &format!("Alice attended event {object}"))]);
        sp.predicate = "attended_event".into();
        let receipt = upsert_fact(&mut store, &sp).unwrap();
        assert_eq!(receipt.status, "inserted", "distinct numeric event identities must not fold");
    }
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 2);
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
fn project_scoped_entities_do_not_leak_across_projects() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ra", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("rb", "b", "beta", "2026-01-01"), "Alice lives in Rome.");
    let (pa, ta) = passage(&store, "ra");
    let (pb, tb) = passage(&store, "rb");
    upsert_fact(&mut store, &spec("alpha-fact", "Paris", "single", "2026-01-01", vec![support(&pa, &ta, "Alice lives in Paris")])).unwrap();
    let mut beta = spec("beta-fact", "Rome", "single", "2026-01-01", vec![support(&pb, &tb, "Alice lives in Rome")]);
    beta.project = "beta".into();
    upsert_fact(&mut store, &beta).unwrap();
    let alpha_entities: i64 = store.conn.query_row(
        "SELECT COUNT(*) FROM entities WHERE project = 'alpha' AND canonical_name = 'Alice'", [], |r| r.get(0),
    ).unwrap();
    let beta_entities: i64 = store.conn.query_row(
        "SELECT COUNT(*) FROM entities WHERE project = 'beta' AND canonical_name = 'Alice'", [], |r| r.get(0),
    ).unwrap();
    assert_eq!((alpha_entities, beta_entities), (1, 1), "same display name is a distinct project-local entity");
    let out = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.facts.len(), 1);
    assert_eq!(out.facts[0].object, "Paris");
}


#[test]
fn fact_scope_does_not_override_tier1_support_eligibility() {
    let (_d, mut store) = test_store();
    // Unscoped Tier-1 evidence is eligible in every scoped read. It can ground
    // a scoped fact, and visibility afterward remains support-derived rather
    // than becoming a second fact-local scope policy.
    imp(&mut store, entry("rs-global", "scope-article", "alpha", "2026-01-01"), "Alice uses Postgres.");
    let (pid, text) = passage(&store, "rs-global");
    let mut sp = spec("scoped-fact", "Postgres", "single", "2026-01-01", vec![support(&pid, &text, "Alice uses Postgres")]);
    sp.predicate = "primary_db".into();
    sp.scope = "prod".into();
    upsert_fact(&mut store, &sp).unwrap();
    let out = search_facts(&store, &projects(), "Alice primary_db", "2026-01-15", "staging", false, 10).unwrap();
    assert_eq!(out.status, "ok", "globally eligible support remains visible in every read scope");
    assert_eq!(out.facts[0].scope, "prod");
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
fn rebuild_index_preserves_durable_facts_and_rebuilds_only_derived_state() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "r1");
    upsert_fact(&mut store, &spec("k", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    store.conn.execute("DELETE FROM facts_fts", []).unwrap();
    store.rebuild_index().unwrap();
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM entities"), 1);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_supports"), 1);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts_fts"), 1);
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
fn revisions_of_one_article_resolve_their_own_revision_url() {
    let (_d, mut store) = test_store();
    let mut e1 = entry("ru1", "article", "alpha", "2026-01-01");
    e1.revision_url = "https://example.test/rev/1".into();
    let mut e2 = entry("ru2", "article", "alpha", "2026-01-02");
    e2.revision_url = "https://example.test/rev/2".into();
    e2.supersedes = Some("ru1".into());
    e2.supersede_mode = "full".into();
    imp(&mut store, e1, "version one");
    imp(&mut store, e2, "version two");
    let p = projects();
    for (revision, expected) in [("ru1", "https://example.test/rev/1"), ("ru2", "https://example.test/rev/2")] {
        let token = citation_token_for_revision(&store, revision).unwrap();
        let opened = store.open_citation_for_projects(&token, &p).unwrap().unwrap();
        assert_eq!(opened.source.revision_url, expected);
    }
}

#[test]
fn audience_write_is_normalized_and_schema_reopen_is_idempotent() {
    let (dir, mut store) = test_store();
    let mut e = entry("ra", "audience-article", "alpha", "2026-01-01");
    e.audience = "beta,gamma".into();
    imp(&mut store, e, "audience text");
    let rows: i64 = store.conn.query_row(
        "SELECT COUNT(*) FROM revision_audiences WHERE revision = 'ra'", [], |r| r.get(0),
    ).unwrap();
    assert_eq!(rows, 2);
    let path = dir.path().join("facts.db");
    drop(store);
    let reopened = Store::open(&path).unwrap();
    assert_eq!(reopened.conn.query_row(
        "SELECT COUNT(*) FROM revision_audiences WHERE revision = 'ra'", [], |r| r.get::<_, i64>(0),
    ).unwrap(), 2);
}
