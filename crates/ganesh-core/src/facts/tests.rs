use super::*;
use std::collections::HashSet;
use std::sync::Mutex;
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
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(), supports,
        support_groups: vec![],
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
fn store_open_atomically_upgrades_legacy_tag_bearing_facts_fts() {
    // Simulate a database written before the revocation-hardening round: its
    // facts_fts rows baked the durable tag union into the indexed text, and
    // no format watermark exists. Opening the store must atomically rebuild
    // the derived index in the current format — no manual rebuild_index, no
    // ONNX inference — so a revoked tag stops matching lexically immediately.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("legacy.db");
    let fact_id;
    {
        let mut store = Store::open(&db).unwrap();
        imp(&mut store, entry("ra", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
        imp(&mut store, entry("rb", "b", "alpha", "2026-01-01"), "Alice lives in Paris.");
        let (pa, ta) = passage(&store, "ra");
        let (pb, tb) = passage(&store, "rb");
        let mut fa = spec("upg-a", "Paris", "single", "2026-01-01", vec![support(&pa, &ta, "Paris")]);
        fa.tags = vec!["sports".into()];
        let receipt = upsert_fact(&mut store, &fa).unwrap();
        fact_id = receipt.fact_id.clone();
        let mut fb = spec("upg-b", "Paris", "single", "2026-01-01", vec![support(&pb, &tb, "Paris")]);
        fb.tags = vec!["zebra".into()];
        upsert_fact(&mut store, &fb).unwrap();

        // Corrupt the index back into the legacy shape: tags in the row,
        // watermark gone — exactly what a pre-upgrade database looks like.
        let legacy = crate::search::stemmed_index_text("", "", "Alice lives_in Paris zebra sports");
        store.conn.execute("UPDATE facts_fts SET index_text = ?2 WHERE fact_id = ?1", params![fact_id, legacy]).unwrap();
        store.conn.execute("DELETE FROM kv_meta WHERE key = 'fact_fts_format'", []).unwrap();
        assert_eq!(count(&store, "SELECT COUNT(*) FROM facts_fts WHERE index_text LIKE '%zebra%'"), 1);
    }
    // Reopen: the upgrade runs inside Store::open with no manual rebuild.
    {
        let store = Store::open(&db).unwrap();
        assert_eq!(count(&store, "SELECT COUNT(*) FROM facts_fts WHERE index_text LIKE '%zebra%'"), 0,
            "open-time upgrade must strip tag content from the derived index");
        let marked: String = store.conn.query_row("SELECT value FROM kv_meta WHERE key = 'fact_fts_format'", [], |r| r.get(0)).unwrap();
        assert_eq!(marked, crate::facts::write::FACT_FTS_FORMAT_VERSION);
        // Idempotent: a second open performs no rewrite and the data is intact.
        drop(store);
    }
    {
        let store = Store::open(&db).unwrap();
        assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1);
        revoke(&store, "rb", "alpha").unwrap();
        let out = search_facts(&store, &projects(), "zebra", "2026-02-01", "", false, 5).unwrap();
        // Control comparison against a clean store that never had the tag:
        // identical outcome with zero manual intervention after open.
        let (_dc, mut control) = test_store();
        imp(&mut control, entry("ra", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
        let (pa, ta) = passage(&control, "ra");
        let mut fa = spec("upg-a", "Paris", "single", "2026-01-01", vec![support(&pa, &ta, "Paris")]);
        fa.tags = vec!["sports".into()];
        upsert_fact(&mut control, &fa).unwrap();
        let reference = search_facts(&control, &projects(), "zebra", "2026-02-01", "", false, 5).unwrap();
        assert_eq!(out.status, reference.status);
        let projection = |o: &crate::facts::FactSearchResponse| -> Vec<(String, Vec<String>)> {
            o.facts.iter().map(|f| (f.fact_id.clone(), f.tags.clone())).collect()
        };
        assert_eq!(projection(&out), projection(&reference), "upgraded store must answer exactly like the clean control");
    }
}

#[test]
fn duplicate_merge_refreshes_fts_only_when_lexical_inputs_change() {
    let fts_rowid = |store: &Store, fact_id: &str| -> i64 {
        store.conn.query_row("SELECT rowid FROM facts_fts WHERE fact_id = ?1", params![fact_id], |r| r.get(0)).unwrap()
    };
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("r2", "a", "alpha", "2026-01-02"), "Alice lives in Paris, still.");
    imp(&mut store, entry("r3", "a", "alpha", "2026-01-03"), "Alice lives in Paris, truly.");
    let (p1, t1) = passage(&store, "r1");
    let (p2, t2) = passage(&store, "r2");
    let (p3, t3) = passage(&store, "r3");

    let mut base = spec("base", "Paris", "multi", "2026-01-01", vec![support(&p1, &t1, "Alice lives in Paris")]);
    base.tags = vec!["sports".into()];
    let receipt = upsert_fact(&mut store, &base).unwrap();
    let fid = receipt.fact_id.clone();
    // The decoy is inserted AFTER the target so it owns max(rowid): FTS5
    // assigns max(rowid)+1 on insert, making any rewrite of the target row
    // visible as a rowid increase rather than a reuse.
    upsert_fact(&mut store, &spec("decoy", "Berlin", "multi", "2026-01-01", vec![support(&p1, &t1, "Alice lives in Paris")])).unwrap();
    let rowid0 = fts_rowid(&store, &fid);

    // (a) Support-only merge: same object, no new tags, no new aliases — the
    // indexed text is byte-identical, so the FTS row must not be rewritten.
    let sup_only = spec("sup-only", "Paris", "multi", "2026-01-01", vec![support(&p2, &t2, "Alice lives in Paris")]);
    assert_eq!(upsert_fact(&mut store, &sup_only).unwrap().status, "merged");
    assert_eq!(fts_rowid(&store, &fid), rowid0, "support-only merge must not rewrite facts_fts");

    // Tag-only merge likewise: tags never participate in the FTS row.
    let mut tag_only = spec("tag-only", "Paris", "multi", "2026-01-01", vec![support(&p2, &t2, "Alice lives in Paris")]);
    tag_only.tags = vec!["health".into()];
    assert_eq!(upsert_fact(&mut store, &tag_only).unwrap().status, "merged");
    assert_eq!(fts_rowid(&store, &fid), rowid0, "tag-only merge must not rewrite facts_fts");

    // (b) A merge carrying a NEW subject alias changes the lexical inputs, so
    // the row must be refreshed and the alias becomes searchable.
    let mut aliased = spec("aliased", "Paris", "multi", "2026-01-01", vec![support(&p3, &t3, "Alice lives in Paris")]);
    aliased.subject_aliases = vec!["Ally".into()];
    assert_eq!(upsert_fact(&mut store, &aliased).unwrap().status, "merged");
    assert_ne!(fts_rowid(&store, &fid), rowid0, "alias-adding merge must refresh facts_fts");
    let fts_text: String = store.conn.query_row("SELECT index_text FROM facts_fts WHERE fact_id = ?1", params![fid], |r| r.get(0)).unwrap();
    assert!(fts_text.contains(&crate::search::stem_token("ally")), "new alias must be lexically indexed: {fts_text}");
}

#[test]
fn merge_linking_object_entity_refreshes_fts() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice likes Paris.");
    imp(&mut store, entry("r2", "a", "alpha", "2026-01-02"), "Alice likes Paris.");
    let (p1, t1) = passage(&store, "r1");
    let (p2, t2) = passage(&store, "r2");

    let base = spec("base-obj", "Paris", "multi", "2026-01-01", vec![support(&p1, &t1, "Alice likes Paris")]);
    let receipt = upsert_fact(&mut store, &base).unwrap();
    let fid = receipt.fact_id.clone();
    upsert_fact(&mut store, &spec("decoy2", "Berlin", "multi", "2026-01-01", vec![support(&p1, &t1, "Alice likes Paris")])).unwrap();
    let rowid0: i64 = store.conn.query_row("SELECT rowid FROM facts_fts WHERE fact_id = ?1", params![fid], |r| r.get(0)).unwrap();

    // Same object text but now with a resolved object entity: linking changes
    // the lexical inputs (the object entity display name joins the text).
    let mut linked = spec("linked-obj", "Paris", "multi", "2026-01-01", vec![support(&p2, &t2, "Alice likes Paris")]);
    linked.object_entity = Some("Paris".into());
    assert_eq!(upsert_fact(&mut store, &linked).unwrap().status, "merged");
    let rowid1: i64 = store.conn.query_row("SELECT rowid FROM facts_fts WHERE fact_id = ?1", params![fid], |r| r.get(0)).unwrap();
    assert_ne!(rowid1, rowid0, "object-linking merge must refresh facts_fts");
    let linked_text: String = store.conn.query_row("SELECT index_text FROM facts_fts WHERE fact_id = ?1", params![fid], |r| r.get(0)).unwrap();
    let baseline = fact_text_tx(&store.conn, &fid).unwrap().0;
    assert_eq!(linked_text, crate::search::stemmed_index_text("", "", &baseline), "refreshed row must reflect the canonical post-merge text");
}

#[test]
fn rebuild_and_reimport_keep_byte_identical_index_and_embedding_inputs() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "r1");
    let mut f1 = spec("k1", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    f1.tags = vec!["zebra".into()];
    let first = upsert_fact(&mut store, &f1).unwrap();
    imp(&mut store, entry("r2", "a", "alpha", "2026-01-02"), "Alice lives in Paris, indeed.");
    let (pid2, text2) = passage(&store, "r2");
    let mut f2 = spec("k2", "Paris", "single", "2026-01-02", vec![support(&pid2, &text2, "Alice lives in Paris")]);
    f2.tags = vec!["sports".into()];
    upsert_fact(&mut store, &f2).unwrap();
    // Scramble insertion order so the union embedding input depends on the
    // canonical ordering rule, not on accident of insertion.
    store.conn.execute("UPDATE fact_revision_tags SET tag = 'aaa-scramble' WHERE fact_id = ?1 AND tag = 'zebra'", params![first.fact_id]).unwrap();
    store.conn.execute("UPDATE fact_revision_tags SET tag = 'zebra' WHERE fact_id = ?1 AND tag = 'aaa-scramble'", params![first.fact_id]).unwrap();

    let before = fact_text_tx(&store.conn, &first.fact_id).unwrap();
    let before_embedding: Option<Vec<u8>> = store.conn.query_row("SELECT embedding FROM facts WHERE fact_id = ?1", params![first.fact_id], |r| r.get(0)).unwrap();
    let before_fts: String = store.conn.query_row("SELECT index_text FROM facts_fts WHERE fact_id = ?1", params![first.fact_id], |r| r.get(0)).unwrap();

    store.rebuild_index().unwrap();
    // Idempotent reimport must not disturb durable fact state either.
    let mut e = entry("r1", "a", "alpha", "2026-01-01");
    let text1 = "Alice lives in Paris.";
    e.sha256 = crate::citation::sha256_hex(text1.as_bytes());
    e.bytes = text1.len() as u64;
    let again = store.import_snapshot(&e, text1.as_bytes()).unwrap();
    assert!(matches!(again, crate::store::ImportOutcome::AlreadyPresent { .. }));
    store.rebuild_index().unwrap();

    let after = fact_text_tx(&store.conn, &first.fact_id).unwrap();
    let after_embedding: Option<Vec<u8>> = store.conn.query_row("SELECT embedding FROM facts WHERE fact_id = ?1", params![first.fact_id], |r| r.get(0)).unwrap();
    let after_fts: String = store.conn.query_row("SELECT index_text FROM facts_fts WHERE fact_id = ?1", params![first.fact_id], |r| r.get(0)).unwrap();
    assert_eq!(before, after, "canonical index inputs must be byte-identical across rebuild and reimport");
    assert_eq!(before_embedding, after_embedding, "durable embeddings are never rewritten by a rebuild");
    assert_eq!(before_fts, after_fts);
    assert!(!after_fts.contains("zebra") && !after_fts.contains("sport"), "tags stay out of the durable FTS row");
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
fn idempotency_is_project_scoped_and_payload_covers_aliases() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ia", "idem-a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("ib", "idem-b", "beta", "2026-01-01"), "Alice lives in Rome.");
    let (pa, ta) = passage(&store, "ia");
    let (pb, tb) = passage(&store, "ib");
    let alpha = spec("same-key", "Paris", "single", "2026-01-01", vec![support(&pa, &ta, "Alice lives in Paris")]);
    let mut beta = spec("same-key", "Rome", "single", "2026-01-01", vec![support(&pb, &tb, "Alice lives in Rome")]);
    beta.project = "beta".into();
    assert_eq!(upsert_fact(&mut store, &alpha).unwrap().status, "inserted");
    assert_eq!(upsert_fact(&mut store, &beta).unwrap().status, "inserted", "same key in another project must be independent");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 2);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_idempotency_keys"), 2);

    let mut changed = alpha.clone();
    changed.subject_aliases = vec!["Alfred".into()];
    assert!(matches!(upsert_fact(&mut store, &changed), Err(StoreError::InvalidFact { .. })), "alias inputs are meaningful idempotency payload");
}

#[test]
fn duplicate_merge_replays_are_durable_and_do_not_refresh_staleness() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("dm1", "dup1", "alpha", "2026-01-01"), "Alice visited Paris.");
    imp(&mut store, entry("dm2", "dup2", "alpha", "2026-01-02"), "Alice visited Paris again.");
    let (p1, t1) = passage(&store, "dm1");
    let (p2, t2) = passage(&store, "dm2");
    let mut first = spec("dm-original", "Paris", "multi", "2026-01-01", vec![support(&p1, &t1, "Alice visited Paris")]);
    first.predicate = "visited_place".into();
    let mut duplicate = spec("dm-merged", "Paris", "multi", "2026-01-02", vec![support(&p2, &t2, "Alice visited Paris")]);
    duplicate.predicate = "visited_place".into();
    let first_receipt = upsert_fact(&mut store, &first).unwrap();
    let merged = upsert_fact(&mut store, &duplicate).unwrap();
    assert_eq!(merged.status, "merged");
    assert_eq!(merged.fact_id, first_receipt.fact_id);

    assert_eq!(upsert_fact(&mut store, &first).unwrap().status, "already_present", "original write must replay even after merge added a support");
    store.conn.execute("UPDATE facts SET last_confirmed_at = '2000-01-01T00:00:00Z' WHERE fact_id = ?1", params![first_receipt.fact_id]).unwrap();
    let replay = upsert_fact(&mut store, &duplicate).unwrap();
    assert_eq!(replay.status, "already_present", "a folded write needs its own durable idempotency receipt");
    let confirmed: String = store.conn.query_row("SELECT last_confirmed_at FROM facts WHERE fact_id = ?1", params![first_receipt.fact_id], |r| r.get(0)).unwrap();
    assert_eq!(confirmed, "2000-01-01T00:00:00Z", "replaying a merged write must not refresh staleness");
}

#[test]
fn conflict_status_is_computed_before_top_k_truncation() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("tk", "topk-conflict", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "tk");
    upsert_fact(&mut store, &spec("tk1", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    upsert_fact(&mut store, &spec("tk2", "Berlin", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Berlin")])).unwrap();
    let out = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 1).unwrap();
    assert_eq!(out.status, "conflicting_evidence");
    assert_eq!(out.facts.len(), 1, "display truncation still applies even though status sees both facts");
    store.conn.execute("UPDATE facts SET staleness_tier='archived' WHERE object_text='Berlin'", []).unwrap();
    let scoped = search_facts(&store, &projects(), "Paris", "2026-01-15", "prod", false, 1).unwrap();
    assert_eq!(scoped.status, "conflicting_evidence");
    assert_eq!(scoped.facts[0].object, "Paris");
}

#[test]
fn broken_facts_fts_fails_closed_instead_of_silent_bm25_loss() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("fts", "fts", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "fts");
    upsert_fact(&mut store, &spec("fts1", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    store.conn.execute("DROP TABLE facts_fts", []).unwrap();
    assert!(search_facts(&store, &projects(), "lives_in", "2026-01-15", "", false, 10).is_err());
}

#[test]
fn ineligible_cross_project_facts_cannot_crowd_out_bm25_recall() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("crowd-a", "crowd-a", "alpha", "2026-01-01"), "Alpha evidence mentions relational storage.");
    imp(&mut store, entry("crowd-b", "crowd-b", "beta", "2026-01-01"), "Beta evidence mentions relational storage.");
    let (pa, ta) = passage(&store, "crowd-a");
    let (pb, tb) = passage(&store, "crowd-b");
    let beta_support = support(&pb, &tb, "relational storage");
    for i in 0..80 {
        let mut sp = spec(&format!("beta-crowd-{i}"), "PostgreSQL", "multi", "2026-01-01", vec![beta_support.clone()]);
        sp.project = "beta".into();
        sp.subject = format!("Person{i:03}");
        sp.subject_aliases = vec![];
        sp.predicate = "primary database choice".into();
        upsert_fact(&mut store, &sp).unwrap();
    }
    let mut alpha = spec("alpha-target", "SQLite", "multi", "2026-01-01", vec![support(&pa, &ta, "relational storage")]);
    alpha.predicate = "primary database choice".into();
    alpha.subject = "Zzz alpha subject".into();
    alpha.subject_aliases = vec![];
    upsert_fact(&mut store, &alpha).unwrap();

    let out = search_facts(&store, &projects(), "primary database choice", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.status, "ok", "private beta facts crowded out the alpha fact: {out:?}");
    assert_eq!(out.facts.len(), 1);
    assert_eq!(out.facts[0].object, "SQLite");
}

#[test]
fn embedder_model_swap_invalidates_and_refreshes_fact_embeddings() {
    if !crate::embed::available() {
        return;
    }
    let (_d, mut store) = test_store();
    imp(&mut store, entry("emb", "emb", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "emb");
    upsert_fact(&mut store, &spec("emb1", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let dim = crate::embed::model_dim();
    assert!(dim > 0);
    let original_len: i64 = store.conn.query_row("SELECT length(embedding) FROM facts", [], |r| r.get(0)).unwrap();
    assert_eq!(original_len as usize, dim * 4);

    let stale_but_wellformed = vec![7u8; dim * 4];
    store.conn.execute("UPDATE facts SET embedding = ?1", params![stale_but_wellformed]).unwrap();
    store.conn.execute("INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('embed_model', 'foreign-model')", []).unwrap();
    store.rebuild_index().unwrap();
    let refreshed: Vec<u8> = store.conn.query_row("SELECT embedding FROM facts", [], |r| r.get(0)).unwrap();
    assert_eq!(refreshed.len(), dim * 4, "stale fact embedding must be nulled and re-embedded");
    assert_ne!(refreshed, vec![7u8; dim * 4], "a well-formed-width foreign-model vector must not survive model invalidation");
}

#[test]
fn legacy_global_fact_idempotency_table_is_rebuilt_project_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE facts (
               fact_id TEXT PRIMARY KEY,
               idempotency_key TEXT NOT NULL UNIQUE,
               project TEXT NOT NULL,
               scope TEXT NOT NULL DEFAULT '',
               subject_entity_id TEXT NOT NULL,
               predicate TEXT NOT NULL,
               object_text TEXT NOT NULL,
               object_entity_id TEXT,
               slot_cardinality TEXT NOT NULL DEFAULT 'multi',
               claim_slot TEXT NOT NULL,
               valid_from TEXT NOT NULL,
               valid_from_epoch INTEGER NOT NULL,
               valid_until TEXT,
               valid_until_epoch INTEGER,
               last_confirmed_at TEXT NOT NULL,
               authority INTEGER NOT NULL DEFAULT 0,
               status TEXT NOT NULL DEFAULT 'active',
               supersedes_fact_id TEXT,
               staleness_tier TEXT NOT NULL DEFAULT 'hot',
               extractor_id TEXT NOT NULL DEFAULT 'manual',
               created_at TEXT NOT NULL,
               embedding BLOB
             );
             INSERT INTO facts VALUES (
               'f-old','same-key','alpha','','e1','lives_in','Paris',NULL,'single','alpha|e1|lives_in|',
               '2026-01-01',1767225600,NULL,NULL,'2026-01-01T00:00:00Z',0,'active',NULL,'hot','test','2026-01-01T00:00:00Z',NULL
             );",
        ).unwrap();
    }
    let store = Store::open(&path).unwrap();
    let ddl: String = store.conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'facts'", [], |r| r.get(0),
    ).unwrap();
    assert!(!ddl.contains("idempotency_key TEXT NOT NULL UNIQUE"));
    assert!(ddl.contains("UNIQUE(project, idempotency_key)"));
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts WHERE fact_id = 'f-old'"), 1);
}

#[test]
fn supports_by_fact_spans_multiple_sql_variable_chunks() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("chunk-r", "chunk-article", "alpha", "2026-01-01"), "chunk evidence");
    let (pid, _) = passage(&store, "chunk-r");
    store.conn.execute(
        "INSERT INTO entities (entity_id, project, canonical_name, entity_kind, first_seen_at, last_seen_at)
         VALUES ('chunk-entity', 'alpha', 'Chunker', 'person', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        [],
    ).unwrap();
    let mut fact_ids = Vec::new();
    for i in 0..501 {
        let fact_id = format!("chunk-fact-{i:03}");
        store.conn.execute(
            "INSERT INTO facts (
               fact_id, idempotency_key, project, scope, subject_entity_id, predicate, object_text,
               object_entity_id, slot_cardinality, claim_slot, valid_from, valid_from_epoch,
               valid_until, valid_until_epoch, last_confirmed_at, authority, status, supersedes_fact_id,
               staleness_tier, extractor_id, created_at, embedding
             ) VALUES (?1,?2,'alpha','','chunk-entity','multi_pred','object',NULL,'multi','chunk-slot',
               '2026-01-01',1767225600,NULL,NULL,'2026-01-01T00:00:00Z',0,'active',NULL,'hot','test',
               '2026-01-01T00:00:00Z',NULL)",
            params![fact_id, format!("chunk-key-{i:03}")],
        ).unwrap();
        store.conn.execute(
            "INSERT INTO fact_supports (fact_id, passage_id, span_start, span_end, span_digest)
             VALUES (?1, ?2, 0, 5, 'chunk-digest')",
            params![fact_id, pid],
        ).unwrap();
        fact_ids.push(fact_id);
    }
    let supports = query::supports_by_fact(&store, &fact_ids).unwrap();
    assert_eq!(supports.len(), 501);
    assert!(fact_ids.iter().all(|id| supports[id].iter().any(|(passage, revision)| passage == &pid && revision == "chunk-r")));
}

#[test]
fn semantic_tags_normalize_and_participate_in_fact_recall() {
    let (_d, mut store) = test_store();
    let text = "I ran five miles this morning and ate oatmeal with berries.";
    imp(&mut store, entry("tags-r", "tags", "alpha", "2026-01-01"), text);
    let (pid, ptext) = passage(&store, "tags-r");
    let mut f = spec("tags-fact", "ran five miles and ate oatmeal with berries", "multi", "2026-01-01", vec![support(&pid, &ptext, "I ran five miles this morning and ate oatmeal with berries")]);
    f.subject = "User".into();
    f.subject_aliases = vec![];
    f.predicate = "did_activity".into();
    f.tags = vec!["Exercise".into(), "food".into(), "exercise".into(), "Food Prep".into()];
    upsert_fact(&mut store, &f).unwrap();
    store.rebuild_index().unwrap();

    let stored: String = store.conn.query_row("SELECT tags FROM facts WHERE idempotency_key = 'tags-fact'", [], |r| r.get(0)).unwrap();
    assert_eq!(stored, "exercise,food,food_prep");
    let out = search_facts(&store, &projects(), "What did I eat after exercise?", "2026-01-15", "", false, 10).unwrap();
    assert!(out.facts.iter().any(|hit| hit.tags == vec!["exercise", "food", "food_prep"]), "tag recall missing: {out:?}");

    let mut reinforce = f.clone();
    reinforce.idempotency_key = "tags-fact-reinforce".into();
    reinforce.tags = vec!["health".into()];
    let merged = upsert_fact(&mut store, &reinforce).unwrap();
    assert_eq!(merged.status, "merged");
    let stored: String = store.conn.query_row("SELECT tags FROM facts WHERE idempotency_key = 'tags-fact'", [], |r| r.get(0)).unwrap();
    assert_eq!(stored, "exercise,food,food_prep,health");
}

#[test]
fn possessive_subentity_and_first_person_user_linking_are_project_local() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("mel-r", "mel", "alpha", "2026-01-01"), "Melanie likes painting.");
    imp(&mut store, entry("fam-r", "fam", "alpha", "2026-01-02"), "Melanie's family enjoys camping at the beach.");
    imp(&mut store, entry("user-r", "user", "alpha", "2026-01-03"), "I worked on wooden model kits.");
    let (p1, t1) = passage(&store, "mel-r");
    let mut melanie = spec("mel-fact", "painting", "multi", "2026-01-01", vec![support(&p1, &t1, "Melanie likes painting")]);
    melanie.subject = "Melanie".into();
    melanie.subject_aliases = vec![];
    melanie.predicate = "likes".into();
    upsert_fact(&mut store, &melanie).unwrap();

    let (p2, t2) = passage(&store, "fam-r");
    let mut family = spec("fam-fact", "camping at the beach", "multi", "2026-01-02", vec![support(&p2, &t2, "Melanie's family enjoys camping at the beach")]);
    family.subject = "Melanie's family".into();
    family.subject_aliases = vec![];
    family.predicate = "did_activity".into();
    family.tags = vec!["hobbies".into()];
    upsert_fact(&mut store, &family).unwrap();

    let (p3, t3) = passage(&store, "user-r");
    let mut user = spec("user-fact", "wooden model kits", "multi", "2026-01-03", vec![support(&p3, &t3, "I worked on wooden model kits")]);
    user.subject = "User".into();
    user.subject_aliases = vec![];
    user.predicate = "created".into();
    user.tags = vec!["hobbies".into()];
    upsert_fact(&mut store, &user).unwrap();

    let out = search_facts(&store, &projects(), "What activities has Melanie done?", "2026-01-15", "", false, 10).unwrap();
    assert!(out.facts.iter().any(|hit| hit.subject == "Melanie's family"), "possessive sub-entity not linked: {out:?}");
    let out = search_facts(&store, &projects(), "What have I worked on?", "2026-01-15", "", false, 10).unwrap();
    assert!(out.facts.iter().any(|hit| hit.subject == "User" && hit.object == "wooden model kits"), "first-person user not resolved: {out:?}");
}

#[test]
fn entity_profile_is_cited_temporal_and_grouped() {
    let (_d, mut store) = test_store();
    let text = "I ran five miles this morning and ate oatmeal with berries.";
    imp(&mut store, entry("profile-r", "profile", "alpha", "2026-01-04"), text);
    let (pid, ptext) = passage(&store, "profile-r");
    let mut f = spec("profile-fact", "ran five miles and ate oatmeal with berries", "multi", "2026-01-04", vec![support(&pid, &ptext, text)]);
    f.subject = "User".into();
    f.subject_aliases = vec![];
    f.predicate = "did_activity".into();
    f.tags = vec!["exercise".into(), "food".into()];
    upsert_fact(&mut store, &f).unwrap();

    let out = crate::facts::profile::build_entity_profiles(
        &store, &projects(), "What did I eat after exercise?", "2026-01-15", "", false, 80,
    ).unwrap();
    assert_eq!(out.status, "ok");
    assert_eq!(out.entity_profiles.len(), 1);
    assert_eq!(out.entity_profiles[0].entity, "User");
    let item = out.entity_profiles[0].categories.iter().flat_map(|c| c.items.iter()).next().expect("profile item");
    assert_eq!(item.object, "ran five miles and ate oatmeal with berries");
    assert_eq!(item.tags, vec!["exercise", "food"]);
    assert_eq!(item.citations.len(), 1);
    let token_count: i64 = store.conn.query_row("SELECT COUNT(*) FROM citations WHERE token = ?1", [&item.citations[0]], |r| r.get(0)).unwrap();
    assert_eq!(token_count, 1);

    let before = crate::facts::profile::build_entity_profiles(
        &store, &projects(), "What did I eat after exercise?", "2026-01-01", "", false, 80,
    ).unwrap();
    assert_eq!(before.status, "insufficient_context");
    assert!(before.entity_profiles.is_empty());
}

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
fn entity_profile_withdraws_when_support_is_revoked() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("profile-revoke-r", "profile", "alpha", "2026-01-04"), "Alice lives in Paris.");
    let (pid, ptext) = passage(&store, "profile-revoke-r");
    upsert_fact(&mut store, &spec("profile-revoke-fact", "Paris", "single", "2026-01-04", vec![support(&pid, &ptext, "Alice lives in Paris")])).unwrap();
    let out = crate::facts::profile::build_entity_profiles(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false, 80).unwrap();
    assert_eq!(out.status, "ok");
    revoke(&store, "profile-revoke-r", "alpha").unwrap();
    let out = crate::facts::profile::build_entity_profiles(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false, 80).unwrap();
    assert_eq!(out.status, "insufficient_context");
    assert!(out.entity_profiles.is_empty());
}




#[test]
fn v1_write_then_v2_enrichment_with_distinct_key_merges_supports_and_tags() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("enrich-r1", "enrich-a", "alpha", "2026-01-01"), "Alice ran five miles.");
    imp(&mut store, entry("enrich-r2", "enrich-b", "alpha", "2026-01-01"), "Alice ran five miles again.");
    let (p1, t1) = passage(&store, "enrich-r1");
    let (p2, t2) = passage(&store, "enrich-r2");
    let mut v1 = spec("extract-v1-key", "ran five miles", "multi", "2026-01-01", vec![support(&p1, &t1, "Alice ran five miles")]);
    v1.predicate = "did_activity".into();
    let first = upsert_fact(&mut store, &v1).unwrap();
    assert_eq!(first.status, "inserted");

    let mut v2 = spec("extract-v2-enriched-key", "ran five miles", "multi", "2026-01-01", vec![
        support(&p1, &t1, "Alice ran five miles"),
        support(&p2, &t2, "Alice ran five miles"),
    ]);
    v2.predicate = "did_activity".into();
    v2.tags = vec!["exercise".into()];
    let second = upsert_fact(&mut store, &v2).unwrap();
    assert_eq!(second.status, "merged", "distinct v2 enrichment key must reach duplicate merging, not idempotency-conflict");
    assert_eq!(second.fact_id, first.fact_id);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_supports"), 2);
    let tags: String = store.conn.query_row("SELECT tags FROM facts WHERE fact_id = ?1", params![first.fact_id], |r| r.get(0)).unwrap();
    assert_eq!(tags, "exercise");
}

#[test]
fn fact_embedding_startup_validator_flags_and_repairs_missing_semantic_watermark() {
    if !crate::embed::available() {
        return;
    }
    let (_d, mut store) = test_store();
    imp(&mut store, entry("startup-wm-r", "startup-wm", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "startup-wm-r");
    upsert_fact(&mut store, &spec("startup-wm-fact", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    store.rebuild_index().unwrap();
    let dim = crate::embed::model_dim();
    let model = crate::embed::model_hash();
    assert!(!crate::store::fact_embeddings_need_rebuild(&store, dim, &model), "freshly rebuilt fact embeddings must be valid");

    store.conn.execute("DELETE FROM kv_meta WHERE key = 'fact_embed_text'", []).unwrap();
    assert!(crate::store::fact_embeddings_need_rebuild(&store, dim, &model), "missing semantic watermark must force startup repair");
    store.rebuild_index().unwrap();
    assert!(!crate::store::fact_embeddings_need_rebuild(&store, dim, &model));
    let watermark = crate::store::kv_meta_get(&store, "fact_embed_text").unwrap();
    assert_eq!(watermark, format!("fact-semantic-v3|{model}"));
}



#[test]
fn tag_order_is_canonical_for_idempotent_replay() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("tag-order-r", "tag-order", "alpha", "2026-01-01"), "Alice ran five miles.");
    let (pid, text) = passage(&store, "tag-order-r");
    let sup = support(&pid, &text, "Alice ran five miles");
    let mut first = spec("tag-order-key", "ran five miles", "multi", "2026-01-01", vec![sup.clone()]);
    first.predicate = "did_activity".into();
    first.tags = vec!["exercise".into(), "health".into()];
    assert_eq!(upsert_fact(&mut store, &first).unwrap().status, "inserted");
    let mut replay = first.clone();
    replay.tags = vec!["health".into(), "exercise".into()];
    let receipt = upsert_fact(&mut store, &replay).unwrap();
    assert_eq!(receipt.status, "already_present", "canonical sorted tags must make reordered replay identical");
    let tags: String = store.conn.query_row("SELECT tags FROM facts", [], |r| r.get(0)).unwrap();
    assert_eq!(tags, "exercise,health");
}

#[test]
fn single_and_multi_cardinalities_never_supersede_conflict_or_merge_across_boundary() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("card-r", "card", "alpha", "2026-01-01"), "Alice recommended Hootsuite. Alice recommended Buffer. Alice recommended Sprout.");
    let (pid, text) = passage(&store, "card-r");
    let write_tool = |store: &mut Store, key: &str, object: &str, cardinality: &str, valid_from: &str| {
        let mut sp = spec(key, object, cardinality, valid_from, vec![support(&pid, &text, &format!("Alice recommended {object}"))]);
        sp.predicate = "recommended".into();
        upsert_fact(store, &sp).unwrap()
    };
    let multi_a = write_tool(&mut store, "card-multi-hoot", "Hootsuite", "multi", "2026-01-01");
    let multi_b = write_tool(&mut store, "card-multi-buffer", "Buffer", "multi", "2026-01-01");
    assert_eq!(multi_a.status, "inserted");
    assert_eq!(multi_b.status, "inserted");

    let single = write_tool(&mut store, "card-single-hoot", "Hootsuite", "single", "2026-01-02");
    assert_eq!(single.status, "inserted");
    let rows: Vec<(String, String, Option<String>)> = {
        let mut stmt = store.conn.prepare(
            "SELECT fact_id, status, valid_until FROM facts WHERE slot_cardinality = 'multi' ORDER BY fact_id"
        ).unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().map(|r| r.unwrap()).collect()
    };
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|(_, status, until)| status == "active" && until.is_none()), "single writes must not conflict or close multi rows: {rows:?}");

    let single_sprout = write_tool(&mut store, "card-single-sprout", "Sprout", "single", "2026-01-03");
    assert_eq!(single_sprout.status, "inserted");
    let multi_sprout = write_tool(&mut store, "card-multi-sprout", "Sprout", "multi", "2026-01-03");
    assert_eq!(multi_sprout.status, "inserted", "multi write must not silently merge into the single row");
    assert_ne!(multi_sprout.fact_id, single_sprout.fact_id);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 5);
    let (_, _, _, multi_conflicted) = crate::facts::cardinality_status_counts(&store).unwrap();
    assert_eq!(multi_conflicted, 0);
}

#[test]
fn entity_profile_preserves_distinct_predicates_for_same_object() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("pred-profile-r1", "pred-profile", "alpha", "2026-01-01"), "Melanie visited Paris.");
    imp(&mut store, entry("pred-profile-r2", "pred-profile", "alpha", "2026-01-01"), "Melanie lives in Paris.");
    let (pid1, text1) = passage(&store, "pred-profile-r1");
    let (pid2, text2) = passage(&store, "pred-profile-r2");
    let mut visited = spec("pred-profile-visited", "Paris", "multi", "2026-01-01", vec![support(&pid1, &text1, "Melanie visited Paris")]);
    visited.subject = "Melanie".into();
    visited.predicate = "visited".into();
    let mut lives = spec("pred-profile-lives", "Paris", "single", "2026-01-01", vec![support(&pid2, &text2, "Melanie lives in Paris")]);
    lives.subject = "Melanie".into();
    lives.predicate = "lives_in".into();
    assert_eq!(upsert_fact(&mut store, &visited).unwrap().status, "inserted");
    assert_eq!(upsert_fact(&mut store, &lives).unwrap().status, "inserted");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts WHERE status = 'active'"), 2);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_supports"), 2);
    let response = crate::facts::profile::build_entity_profiles(&store, &projects(), "Melanie visited Paris", "2026-01-15", "", false, 20).unwrap();
    assert_eq!(response.status, "ok");
    let items = response.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).collect::<Vec<_>>();
    let predicates: Vec<&str> = items.iter().map(|i| i.predicate.as_str()).collect();
    assert!(predicates.contains(&"visited"), "{predicates:?}");
    assert!(predicates.contains(&"lives_in"), "{predicates:?}");
    let visited_item = items.iter().find(|i| i.predicate == "visited").unwrap();
    let lives_item = items.iter().find(|i| i.predicate == "lives_in").unwrap();
    assert_ne!(visited_item.citations, lives_item.citations, "citations must stay attached to their own predicate");
}

#[test]
fn entity_profile_historical_as_of_returns_superseded_valid_fact() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("hist-r", "hist", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "hist-r");
    upsert_fact(&mut store, &spec("hist-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    upsert_fact(&mut store, &spec("hist-berlin", "Berlin", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Berlin")])).unwrap();

    let jan = crate::facts::profile::build_entity_profiles(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(jan.status, "ok");
    let jan_objects = jan.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).map(|i| i.object.as_str()).collect::<Vec<_>>();
    assert_eq!(jan_objects, vec!["Paris"], "historical as_of must expose the still-valid superseded fact: {jan:?}");

    let feb = crate::facts::profile::build_entity_profiles(&store, &projects(), "Where does Alice live?", "2026-02-15", "", false, 10).unwrap();
    assert_eq!(feb.status, "ok");
    let feb_objects = feb.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).map(|i| i.object.as_str()).collect::<Vec<_>>();
    assert_eq!(feb_objects, vec!["Berlin"], "current as_of must expose only the successor: {feb:?}");
}

#[test]
fn entity_profile_uses_visibly_shared_cross_project_support_without_oracle_leak() {
    let (_d, mut store) = test_store();
    let mut shared = entry("shared-r", "shared", "alpha", "2026-01-01");
    shared.audience = "beta".into();
    imp(&mut store, shared, "Alice visited Paris.");
    imp(&mut store, entry("private-r", "private", "alpha", "2026-01-01"), "Bob visited Rome.");

    let (pid, text) = passage(&store, "shared-r");
    let mut alice = spec("shared-alice", "Paris", "multi", "2026-01-01", vec![support(&pid, &text, "Alice visited Paris")]);
    alice.subject = "Alice".into();
    alice.subject_aliases = vec![];
    alice.predicate = "visited".into();
    upsert_fact(&mut store, &alice).unwrap();

    let (ppid, ptext) = passage(&store, "private-r");
    let mut bob = spec("private-bob", "Rome", "multi", "2026-01-01", vec![support(&ppid, &ptext, "Bob visited Rome")]);
    bob.subject = "Bob".into();
    bob.subject_aliases = vec![];
    bob.predicate = "visited".into();
    upsert_fact(&mut store, &bob).unwrap();

    // A scan decoding unrelated private rows would fail on this invalid
    // TEXT value. This checks the indexed boundary without a timing cutoff.
    store.conn.execute("UPDATE facts SET object_text=x'ff' WHERE idempotency_key='private-bob'", []).unwrap();
    let beta_projects = vec!["beta".to_string()];
    let out = crate::facts::profile::build_entity_profiles(&store, &beta_projects, "Where did Alice go?", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.status, "ok", "explicitly shared alpha support should make the alpha fact visible to beta");
    assert_eq!(out.entity_profiles.len(), 1);
    assert_eq!(out.entity_profiles[0].entity, "Alice");
    let item = out.entity_profiles[0].categories.iter().flat_map(|c| c.items.iter()).next().unwrap();
    assert_eq!(item.object, "Paris");
    assert_eq!(item.citations.len(), 1);
    let citation_rows: i64 = store.conn.query_row("SELECT COUNT(*) FROM citations WHERE token = ?1", [&item.citations[0]], |r| r.get(0)).unwrap();
    assert_eq!(citation_rows, 1);

    let oracle = crate::facts::profile::build_entity_profiles(&store, &beta_projects, "Where did Bob go?", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(oracle.status, "insufficient_context", "unshared alpha facts/entities must not become an existence oracle");
    assert!(oracle.entity_profiles.is_empty());

    revoke(&store, "shared-r", "beta").unwrap();
    let withdrawn = crate::facts::profile::build_entity_profiles(&store, &beta_projects, "Where did Alice go?", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(withdrawn.status, "insufficient_context");
    assert!(withdrawn.entity_profiles.is_empty(), "revoking the sharing grant must remove the foreign entity profile completely");
}

#[test]
fn entity_profile_dedup_preserves_entity_and_polarity_boundaries_and_cap() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("prof-dedup-a", "prof-dedup-a", "alpha", "2026-01-01"), "Melanie did pottery.");
    imp(&mut store, entry("prof-dedup-b", "prof-dedup-b", "alpha", "2026-01-01"), "Melanie created pottery.");
    imp(&mut store, entry("prof-dedup-c", "prof-dedup-c", "alpha", "2026-01-01"), "Melanie's son tried pottery.");
    imp(&mut store, entry("prof-dedup-d", "prof-dedup-d", "alpha", "2026-01-01"), "Melanie dislikes pottery.");

    let write_pottery = |store: &mut Store, key: &str, revision: &str, subject: &str, predicate: &str, valid_from: &str, quote: &str| {
        let (pid, text) = passage(store, revision);
        let mut sp = spec(key, "pottery", "multi", valid_from, vec![support(&pid, &text, quote)]);
        sp.subject = subject.into();
        sp.subject_aliases = vec![];
        sp.predicate = predicate.into();
        sp.tags = vec!["hobbies".into()];
        upsert_fact(store, &sp).unwrap()
    };
    write_pottery(&mut store, "prof-dedup-f1", "prof-dedup-a", "Melanie", "did_activity", "2026-01-01", "Melanie did pottery");
    write_pottery(&mut store, "prof-dedup-f2", "prof-dedup-b", "Melanie", "did_activity", "2026-01-02", "Melanie created pottery");
    write_pottery(&mut store, "prof-dedup-f3", "prof-dedup-c", "Melanie's son", "did_activity", "2026-01-03", "Melanie's son tried pottery");
    write_pottery(&mut store, "prof-dedup-f4", "prof-dedup-d", "Melanie", "dislikes", "2026-01-04", "Melanie dislikes pottery");

    let out = crate::facts::profile::build_entity_profiles(
        &store, &projects(), "What pottery activities has Melanie done?", "2026-01-15", "", false, 10,
    ).unwrap();
    assert_eq!(out.status, "ok");
    assert_eq!(out.entity_profiles.len(), 1);
    let items = out.entity_profiles[0].categories.iter().flat_map(|c| c.items.iter()).collect::<Vec<_>>();
    assert_eq!(items.len(), 3, "same-entity positives must merge, while linked subject and negative polarity survive: {items:?}");

    let positive = items.iter().filter(|item| item.subject == "Melanie" && item.predicate != "dislikes").collect::<Vec<_>>();
    assert_eq!(positive.len(), 1, "positive same-entity near-duplicates merged incorrectly: {items:?}");
    assert_eq!(positive[0].citations.len(), 2, "merged positive item must union both citations");
    assert!(items.iter().any(|item| item.subject == "Melanie's son" && item.citations.len() == 1),
        "linked sub-entity fact must remain separately attributed: {items:?}");
    assert!(items.iter().any(|item| item.subject == "Melanie" && item.predicate == "dislikes" && item.citations.len() == 1),
        "opposite-polarity fact must not be overwritten by positive pottery facts: {items:?}");

    let capped = crate::facts::profile::build_entity_profiles(
        &store, &projects(), "What pottery activities has Melanie done?", "2026-01-15", "", false, 2,
    ).unwrap();
    let capped_count = capped.entity_profiles.iter()
        .flat_map(|profile| profile.categories.iter())
        .flat_map(|category| category.items.iter())
        .count();
    assert_eq!(capped_count, 2, "max_facts_per_entity must be a hard per-entity output bound");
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
fn missing_fact_semantic_watermark_regenerates_fact_embeddings() {
    if !crate::embed::available() {
        return;
    }
    let (_d, mut store) = test_store();
    imp(&mut store, entry("wm-r", "wm", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "wm-r");
    upsert_fact(&mut store, &spec("wm-fact", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let dim = crate::embed::model_dim();
    assert!(dim > 0);
    let original: Vec<u8> = store.conn.query_row("SELECT embedding FROM facts", [], |r| r.get(0)).unwrap();
    assert_eq!(original.len(), dim * 4);

    let legacy_but_wellformed = vec![7u8; dim * 4];
    store.conn.execute("UPDATE facts SET embedding = ?1", params![legacy_but_wellformed]).unwrap();
    store.conn.execute("DELETE FROM kv_meta WHERE key = 'fact_embed_text'", []).unwrap();
    store.rebuild_index().unwrap();

    let refreshed: Vec<u8> = store.conn.query_row("SELECT embedding FROM facts", [], |r| r.get(0)).unwrap();
    assert_eq!(refreshed.len(), dim * 4);
    assert_ne!(refreshed, vec![7u8; dim * 4], "missing fact semantic watermark must invalidate legacy vectors");
    assert_eq!(refreshed, original, "regenerated vector should be deterministic for unchanged fact text/model");
    let watermark: String = store.conn.query_row("SELECT value FROM kv_meta WHERE key = 'fact_embed_text'", [], |r| r.get(0)).unwrap();
    assert!(watermark.starts_with("fact-semantic-v3|"), "unexpected watermark {watermark:?}");
}

#[test]
fn ambiguous_alias_canonical_write_creates_and_reuses_exact_entity() {
    let (_d, mut store) = test_store();
    let first = write::resolve_or_create_entity(&mut store, "alpha", "Token bridge design", &["token bridges".into()], "topic").unwrap();
    let second = write::resolve_or_create_entity(&mut store, "alpha", "Cross-chain token bridge ecosystem", &["token bridges".into()], "topic").unwrap();
    assert_ne!(first, second);

    imp(&mut store, entry("alias-r", "alias", "alpha", "2026-01-01"), "Token bridges need careful monitoring. Token bridges use audits.");
    let (pid, text) = passage(&store, "alias-r");
    let s1 = support(&pid, &text, "Token bridges need careful monitoring");
    let mut f1 = spec("alias-write-1", "careful monitoring", "multi", "2026-01-01", vec![s1]);
    f1.subject = "token bridges".into();
    f1.subject_aliases = vec![];
    f1.entity_kind = "topic".into();
    f1.predicate = "recommended".into();
    upsert_fact(&mut store, &f1).unwrap();

    let canonical_id: String = store.conn.query_row(
        "SELECT entity_id FROM entities WHERE project = 'alpha' AND canonical_name = 'token bridges'", [], |r| r.get(0),
    ).unwrap();
    assert_ne!(canonical_id, first);
    assert_ne!(canonical_id, second);
    let subject1: String = store.conn.query_row(
        "SELECT subject_entity_id FROM facts WHERE idempotency_key = 'alias-write-1'", [], |r| r.get(0),
    ).unwrap();
    assert_eq!(subject1, canonical_id);

    let s2 = support(&pid, &text, "Token bridges use audits");
    let mut f2 = spec("alias-write-2", "audits", "multi", "2026-01-02", vec![s2]);
    f2.subject = "Token Bridges".into();
    f2.subject_aliases = vec![];
    f2.entity_kind = "topic".into();
    f2.predicate = "recommended".into();
    upsert_fact(&mut store, &f2).unwrap();
    let subject2: String = store.conn.query_row(
        "SELECT subject_entity_id FROM facts WHERE idempotency_key = 'alias-write-2'", [], |r| r.get(0),
    ).unwrap();
    assert_eq!(subject2, canonical_id, "exact canonical owner must win over ambiguous aliases");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM entities WHERE project = 'alpha'"), 3);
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
fn first_person_profile_matching_is_pronoun_based_not_recommendation_based() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("fp-r", "fp", "alpha", "2026-01-01"), "User bought a Sony A7R IV camera.");
    let (pid, text) = passage(&store, "fp-r");
    let mut f = spec("fp-sony", "Sony A7R IV camera", "multi", "2026-01-01", vec![support(&pid, &text, "Sony A7R IV camera")]);
    f.subject = "User".into();
    f.subject_aliases = vec![];
    f.predicate = "uses_tool".into();
    f.tags = vec!["tools".into()];
    upsert_fact(&mut store, &f).unwrap();
    let mine = crate::facts::profile::build_entity_profiles(&store, &projects(), "Can you suggest some accessories that would complement my current photography setup?", "2026-01-15", "", false, 20).unwrap();
    assert_eq!(mine.status, "ok");
    assert!(mine.entity_profiles.iter().any(|p| p.entity == "User"));
    assert!(mine.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).any(|i| i.object.contains("Sony A7R IV")));
    for query in ["What restaurant did John recommend?", "Suggest a book for Alice"] {
        let out = crate::facts::profile::build_entity_profiles(&store, &projects(), query, "2026-01-15", "", false, 20).unwrap();
        assert!(out.entity_profiles.is_empty(), "{query} must not inject User");
    }
}

#[test]
fn duplicate_merge_enriches_object_entity_kind_alias_tags_and_canonical_embedding() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("enrich-r", "enrich", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "enrich-r");
    let sup = support(&pid, &text, "Alice lives in Paris");
    let mut base = spec("enrich-base", "Paris", "multi", "2026-01-01", vec![sup.clone()]);
    base.subject_aliases = vec![];
    base.entity_kind = "other".into();
    base.predicate = "lives_in".into();
    upsert_fact(&mut store, &base).unwrap();
    let mut enriched = spec("enrich-more", "Paris", "multi", "2026-01-01", vec![sup]);
    enriched.subject_aliases = vec!["Ally".into()];
    enriched.entity_kind = "person".into();
    enriched.predicate = "lives_in".into();
    enriched.object_entity = Some("Paris".into());
    enriched.tags = vec!["residence".into()];
    let receipt = upsert_fact(&mut store, &enriched).unwrap();
    assert_eq!(receipt.status, "merged");
    assert!(receipt.object_entity_id.is_some(), "receipt exposes post-merge object entity");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts WHERE object_entity_id IS NOT NULL AND tags LIKE '%residence%'"), 1);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM entities WHERE canonical_name = 'Alice' AND entity_kind = 'person'"), 1);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM entity_aliases WHERE alias_norm = 'ally'"), 1);
}

#[test]
fn distinct_object_entities_never_merge_and_earlier_single_onset_is_distinct() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("obj-r", "obj", "alpha", "2026-01-01"), "Alice visited Paris. Alice lived in Paris.");
    let (pid, text) = passage(&store, "obj-r");
    let mut a = spec("obj-a", "Paris", "multi", "2026-01-01", vec![support(&pid, &text, "Alice visited Paris")]);
    a.predicate = "visited".into();
    a.object_entity = Some("Paris".into());
    upsert_fact(&mut store, &a).unwrap();
    let mut b = spec("obj-b", "Paris", "multi", "2026-01-01", vec![support(&pid, &text, "Alice visited Paris")]);
    b.predicate = "visited".into();
    b.object_entity = Some("City of Paris".into());
    let rb = upsert_fact(&mut store, &b).unwrap();
    assert_eq!(rb.status, "inserted", "distinct resolved object entities must not merge");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts WHERE predicate = 'visited'"), 2);

    let mut later = spec("time-later", "Paris", "single", "2026-02-01", vec![support(&pid, &text, "Alice lived in Paris")]);
    later.predicate = "current_residence".into();
    upsert_fact(&mut store, &later).unwrap();
    let mut earlier = spec("time-earlier", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lived in Paris")]);
    earlier.predicate = "current_residence".into();
    let re = upsert_fact(&mut store, &earlier).unwrap();
    assert_eq!(re.status, "inserted", "earlier onset must not be swallowed by later open singleton");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts WHERE predicate = 'current_residence'"), 2);
}

#[test]
fn incremental_fact_writes_certify_embedding_watermark_after_reopen() {
    if !crate::embed::available() { return; }
    let (d, mut store) = test_store();
    imp(&mut store, entry("wm-inc-r", "wm-inc", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "wm-inc-r");
    upsert_fact(&mut store, &spec("wm-inc", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    drop(store);
    let reopened = Store::open(&d.path().join("facts.db")).unwrap();
    assert!(!crate::store::fact_embeddings_need_rebuild(&reopened, crate::embed::model_dim(), &crate::embed::model_hash()));
}

#[test]
fn incremental_write_never_certifies_preexisting_multirow_store() {
    if !crate::embed::available() { return; }
    let (_d, mut store) = test_store();
    imp(&mut store, entry("wm-pre-r", "wm-pre", "alpha", "2026-01-01"), "Alice lives in Paris. Alice likes tea. Alice owns cameras.");
    let (pid, text) = passage(&store, "wm-pre-r");
    upsert_fact(&mut store, &spec("wm-pre-1", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    upsert_fact(&mut store, &spec("wm-pre-2", "tea", "multi", "2026-01-01", vec![support(&pid, &text, "Alice likes tea")])).unwrap();
    // Simulate a legacy store: no semantic watermark at all, multiple rows.
    store.conn.execute("DELETE FROM kv_meta WHERE key = 'fact_embed_text'", []).unwrap();
    upsert_fact(&mut store, &spec("wm-pre-3", "cameras", "multi", "2026-01-01", vec![support(&pid, &text, "Alice owns cameras")])).unwrap();
    assert!(
        crate::store::kv_meta_get(&store, "fact_embed_text").is_none(),
        "one incremental write must not certify a pre-existing multi-row table as fact-semantic-v3"
    );
    assert!(
        crate::store::fact_embeddings_need_rebuild(&store, crate::embed::model_dim(), &crate::embed::model_hash()),
        "missing watermark must still force rebuild certification"
    );

    // Same guard for a stale v1/v2 watermark: the incremental writer must
    // leave it untouched rather than silently upgrading the certification.
    store.conn.execute(
        "INSERT OR REPLACE INTO kv_meta (key, value) VALUES ('fact_embed_text', 'fact-semantic-v1|legacy')", [],
    ).unwrap();
    upsert_fact(&mut store, &spec("wm-pre-4", "more tea", "multi", "2026-01-01", vec![support(&pid, &text, "Alice likes tea")])).unwrap();
    assert_eq!(
        crate::store::kv_meta_get(&store, "fact_embed_text").as_deref(),
        Some("fact-semantic-v1|legacy"),
        "stale watermark must be left for rebuild_index, never overwritten by an incremental write"
    );
}

#[test]
fn pre_m36b_corrupted_multi_rows_repair_once_and_closed_rows_are_preserved() {
    let (d, mut store) = test_store();
    imp(&mut store, entry("repair-r", "repair", "alpha", "2026-01-01"), "Alice visited Paris. Alice visited Berlin.");
    let (pid, text) = passage(&store, "repair-r");
    let mut a = spec("repair-a", "Paris", "multi", "2026-01-01", vec![support(&pid, &text, "Alice visited Paris")]);
    a.predicate = "visited".into();
    upsert_fact(&mut store, &a).unwrap();
    let mut b = spec("repair-b", "Berlin", "multi", "2026-01-02", vec![support(&pid, &text, "Alice visited Berlin")]);
    b.predicate = "visited".into();
    upsert_fact(&mut store, &b).unwrap();
    let fa: String = store.conn.query_row("SELECT fact_id FROM facts WHERE idempotency_key='repair-a'", [], |r| r.get(0)).unwrap();
    let fb: String = store.conn.query_row("SELECT fact_id FROM facts WHERE idempotency_key='repair-b'", [], |r| r.get(0)).unwrap();
    // A lone singleton in the SAME claim slot: the corrupted multi rows and
    // this single row share predicate/project/subject/scope, so the slot is
    // "affected" and the singleton was contaminated by the old cross-
    // cardinality bug. rows.len() <= 1 inside apply_belief_revision_tx can
    // never heal it, so the migration must repair it directly.
    let mut single = spec("repair-single", "Lisbon", "single", "2026-01-01", vec![support(&pid, &text, "Alice visited Paris")]);
    single.predicate = "visited".into();
    upsert_fact(&mut store, &single).unwrap();
    let fs: String = store.conn.query_row("SELECT fact_id FROM facts WHERE idempotency_key='repair-single'", [], |r| r.get(0)).unwrap();
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 3);

    store.conn.execute("UPDATE facts SET status='superseded', valid_until='2026-01-02', valid_until_epoch=1767225600, supersedes_fact_id=?2 WHERE fact_id=?1", params![fa, fb]).unwrap();
    store.conn.execute("UPDATE facts SET valid_until='2026-01-03', valid_until_epoch=1767312000, staleness_tier='archived' WHERE fact_id=?1", params![fb]).unwrap();
    store.conn.execute("UPDATE facts SET status='superseded', valid_until='2026-01-02', valid_until_epoch=1767225600, supersedes_fact_id=?2 WHERE fact_id=?1", params![fs, fa]).unwrap();
    store.conn.execute("DELETE FROM kv_meta WHERE key='multi_timeline_repaired_v1'", []).unwrap();
    drop(store);
    let path = d.path().join("facts.db");
    let store = Store::open(&path).unwrap();
    let (status, until): (String, Option<String>) = store.conn.query_row("SELECT status, valid_until FROM facts WHERE fact_id=?1", params![fa], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(status, "active");
    assert_eq!(until, None);
    let (bstatus, buntil): (String, Option<String>) = store.conn.query_row("SELECT status, valid_until FROM facts WHERE fact_id=?1", params![fb], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(bstatus, "active");
    assert_eq!(buntil.as_deref(), Some("2026-01-03"), "valid active closed multi rows are preserved");
    let (sstatus, suntil, ssupersede): (String, Option<String>, Option<String>) = store.conn.query_row(
        "SELECT status, valid_until, supersedes_fact_id FROM facts WHERE fact_id=?1", params![fs],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).unwrap();
    assert_eq!(sstatus, "active", "lone contaminated singleton must be restored active");
    assert_eq!(suntil, None);
    assert_eq!(ssupersede, None);
    let audits: i64 = count(&store, "SELECT COUNT(*) FROM audit_events WHERE event='fact-timeline-repaired'");
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(count(&store, "SELECT COUNT(*) FROM audit_events WHERE event='fact-timeline-repaired'"), audits, "second reopen is a no-op");
}

fn spec_scoped_object(key: &str, object: &str, object_entity: Option<&str>, cardinality: &str, valid_from: &str, scope: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    let mut s = spec(key, object, cardinality, valid_from, supports);
    s.object_entity = object_entity.map(str::to_string);
    s.scope = scope.to_string();
    s
}

#[test]
fn profile_object_scope_correction_does_not_resurrect_base() {
    // Alice's base location is Paris; a scoped prod correction says Berlin.
    // Querying "Paris" under scope=prod must load the complete logical slot —
    // including the Berlin row that never touches the Paris entity — so the
    // scoped override suppresses the base belief exactly as in search_facts.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("sc-op", "scope-parity", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "sc-op");
    upsert_fact(&mut store, &spec_scoped_object("base-paris", "Paris", Some("Paris"), "single", "2026-01-01", "", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let correction = spec_scoped_object("prod-berlin", "Berlin", Some("Berlin"), "single", "2026-02-01", "prod", vec![support(&pid, &text, "Alice lives in Berlin")]);
    upsert_fact(&mut store, &correction).unwrap();

    let search = search_facts(&store, &projects(), "Paris", "2026-02-15", "prod", false, 10).unwrap();
    assert!(
        !search.facts.iter().any(|f| f.object == "Paris" && f.predicate == "lives_in"),
        "search must suppress the base Paris belief under the prod overlay: {:?}", search.facts
    );
    let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "Paris", "2026-02-15", "prod", false, 80).unwrap();
    let items: Vec<&crate::facts::profile::EntityProfileItem> = profiles
        .entity_profiles
        .iter()
        .flat_map(|p| p.categories.iter())
        .flat_map(|c| c.items.iter())
        .collect();
    assert!(
        !items.iter().any(|i| i.object == "Paris" && i.predicate == "lives_in"),
        "profile must not resurrect the suppressed base belief, got {:?}", items
    );
}

#[test]
fn profile_search_belief_state_parity() {
    // Across scoped overrides, supersession, archival and revocation, no item
    // exposed in an entity profile may be a fact the same read suppresses in
    // search. The comparison is one-directional because search additionally
    // applies query-recall display constraints that profiles do not.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("pp1", "parity", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin. Alice likes tea. Alice likes coffee. Alice uses emacs.");
    let (pid, text) = passage(&store, "pp1");
    upsert_fact(&mut store, &spec_scoped_object("pb", "Paris", None, "single", "2026-01-01", "", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let mut correction = spec_scoped_object("pc", "Berlin", None, "single", "2026-02-01", "prod", vec![support(&pid, &text, "Alice lives in Berlin")]);
    correction.predicate = "lives_in".into();
    upsert_fact(&mut store, &correction).unwrap();
    let mut tea = spec("tea", "tea", "multi", "2026-01-01", vec![support(&pid, &text, "Alice likes tea")]);
    tea.predicate = "likes".into();
    upsert_fact(&mut store, &tea).unwrap();
    let mut coffee = spec("coffee", "coffee", "multi", "2026-01-01", vec![support(&pid, &text, "Alice likes coffee")]);
    coffee.predicate = "likes".into();
    upsert_fact(&mut store, &coffee).unwrap();
    // Revocation withdraws the emacs fact's only support: it must vanish from
    // both read paths even though its durable row still exists.
    imp(&mut store, entry("pp2", "parity2", "alpha", "2026-01-02"), "Alice uses emacs daily.");
    let (p2, t2) = passage(&store, "pp2");
    let mut emacs = spec("emacs", "emacs", "multi", "2026-01-02", vec![support(&p2, &t2, "Alice uses emacs")]);
    emacs.predicate = "uses_tool".into();
    upsert_fact(&mut store, &emacs).unwrap();
    revoke(&store, "pp2", "alpha").unwrap();

    for scope in ["", "prod"] {
        let search = search_facts(&store, &projects(), "Alice", "2026-02-15", scope, false, 50).unwrap();
        let visible: std::collections::HashSet<(String, String)> = search
            .facts
            .iter()
            .map(|f| (f.predicate.clone(), f.object.clone()))
            .collect();
        let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "Alice", "2026-02-15", scope, false, 80).unwrap();
        for profile in &profiles.entity_profiles {
            for category in &profile.categories {
                for item in &category.items {
                    assert!(
                        visible.contains(&(item.predicate.clone(), item.object.clone())),
                        "profile exposes ({} {}) suppressed by search in scope {scope:?}: {:?}",
                        item.predicate, item.object, search.facts
                    );
                }
            }
        }
    }
    // Sanity: the revoked fact is in neither path, the prod overlay dominates.
    let prod = search_facts(&store, &projects(), "Alice", "2026-02-15", "prod", false, 50).unwrap();
    assert!(!prod.facts.iter().any(|f| f.object == "emacs"));
    assert!(!prod.facts.iter().any(|f| f.object == "Paris" && f.predicate == "lives_in"));
    assert!(prod.facts.iter().any(|f| f.object == "Berlin"));
}

#[test]
fn large_profile_entity_sets_respect_sql_limits() {
    // 2,000 linked subentities exceed SQLite's 999 bound-parameter ceiling in
    // a single IN list; chunked loading must carry the profile build without
    // error. The possessive naming makes every one a linked subentity of
    // Alice, so one query mention matches the whole set.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("big", "big-set", "alpha", "2026-01-01"), "Alice likes tea.");
    let (pid, text) = passage(&store, "big");
    let mut tea = spec("tea-big", "tea", "multi", "2026-01-01", vec![support(&pid, &text, "Alice likes tea")]);
    tea.predicate = "likes".into();
    upsert_fact(&mut store, &tea).unwrap();
    let now = crate::types::now_rfc3339();
    for i in 0..2000 {
        let norm = format!("alice's toy{i}");
        let id = crate::facts::entity_id_for("alpha", &norm);
        store.conn.execute(
            "INSERT OR IGNORE INTO entities (entity_id, project, canonical_name, entity_kind, first_seen_at, last_seen_at) VALUES (?1,'alpha',?2,'other',?3,?3)",
            params![id, format!("Alice's toy{i}"), now],
        ).unwrap();
    }
    let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "What does Alice like?", "2026-01-15", "", false, 80).unwrap();
    assert_eq!(profiles.status, "ok");
    assert_eq!(profiles.entity_profiles.len(), 1);
    assert_eq!(profiles.entity_profiles[0].entity, "Alice");
}

#[test]
fn single_same_text_distinct_object_ids_conflict() {
    // Two singleton writes with identical object_text but distinct resolved
    // object entities at the same valid time are different beliefs: they must
    // never collapse into one row, and the slot surfaces a conflict.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("dup-id", "dup-identity", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "dup-id");
    let france = spec_scoped_object("paris-france", "Paris", Some("Paris, France"), "single", "2026-01-01", "", vec![support(&pid, &text, "Alice lives in Paris")]);
    let texas = spec_scoped_object("paris-texas", "Paris", Some("Paris, Texas"), "single", "2026-01-01", "", vec![support(&pid, &text, "Alice lives in Paris")]);
    let first = upsert_fact(&mut store, &france).unwrap();
    let second = upsert_fact(&mut store, &texas).unwrap();
    assert_eq!(first.status, "inserted");
    assert_eq!(second.status, "inserted", "distinct object entities must not merge: {second:?}");
    assert_ne!(first.fact_id, second.fact_id);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 2);
    let out = search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.status, "conflicting_evidence", "same-text distinct-entity singletons conflict, got {out:?}");
}

#[test]
fn profile_preserves_distinct_object_entity_ids() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("dp", "dup-profile", "alpha", "2026-01-01"), "Alice visited Paris. Alice visited Paris again.");
    let (pid, text) = passage(&store, "dp");
    let mut france = spec_scoped_object("visit-france", "Paris", Some("Paris, France"), "multi", "2026-01-01", "", vec![support(&pid, &text, "Alice visited Paris")]);
    france.predicate = "likes".into();
    let mut texas = spec_scoped_object("visit-texas", "Paris", Some("Paris, Texas"), "multi", "2026-01-01", "", vec![support(&pid, &text, "Alice visited Paris")]);
    texas.predicate = "likes".into();
    upsert_fact(&mut store, &france).unwrap();
    upsert_fact(&mut store, &texas).unwrap();
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 2);
    let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "Alice", "2026-01-15", "", false, 80).unwrap();
    let items: Vec<&crate::facts::profile::EntityProfileItem> = profiles
        .entity_profiles
        .iter()
        .flat_map(|p| p.categories.iter())
        .flat_map(|c| c.items.iter())
        .filter(|i| i.object == "Paris")
        .collect();
    assert_eq!(items.len(), 2, "distinct object entities with identical text remain separate profile items");
}

#[test]
fn episode_same_object_different_occurrences_survive() {
    // Episodic semantics: two different-dated occurrences of the same event
    // are distinct countable episodes in both search and profile.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ep1", "episodes", "alpha", "2026-01-01"), "Alice visited Paris. Alice visited Paris again.");
    let (pid, text) = passage(&store, "ep1");
    let mut first = spec("ep-jan", "Paris", "multi", "2026-01-01", vec![support(&pid, &text, "Alice visited Paris")]);
    first.predicate = "visited".into();
    first.fact_semantics = "episode".into();
    let mut second = spec("ep-jan10", "Paris", "multi", "2026-01-10", vec![support(&pid, &text, "Alice visited Paris again")]);
    second.predicate = "visited".into();
    second.fact_semantics = "episode".into();
    let r1 = upsert_fact(&mut store, &first).unwrap();
    let r2 = upsert_fact(&mut store, &second).unwrap();
    assert_eq!(r1.status, "inserted");
    assert_eq!(r2.status, "inserted", "different-dated episodes must not merge: {r2:?}");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 2);
    let out = search_facts(&store, &projects(), "Alice visited Paris", "2026-02-01", "", false, 10).unwrap();
    assert_eq!(out.facts.len(), 2, "both episodes visible in search: {:?}", out.facts);
    let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "Alice visited Paris", "2026-02-01", "", false, 80).unwrap();
    let items: Vec<&crate::facts::profile::EntityProfileItem> = profiles
        .entity_profiles
        .iter()
        .flat_map(|p| p.categories.iter())
        .flat_map(|c| c.items.iter())
        .filter(|i| i.predicate == "visited" && i.object == "Paris")
        .collect();
    assert_eq!(items.len(), 2, "both episodes visible in profile");
}

#[test]
fn episode_reassertion_same_occurrence_merges() {
    // Re-asserting the SAME event date reinforces one occurrence: a second
    // passage dated later but with valid_from of the original occurrence folds
    // citations into the existing episode row.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ep2a", "ep-a", "alpha", "2026-01-01"), "Alice visited Paris.");
    imp(&mut store, entry("ep2b", "ep-b", "alpha", "2026-01-10"), "She mentioned the Paris trip again.");
    let (pa, ta) = passage(&store, "ep2a");
    let (pb, tb) = passage(&store, "ep2b");
    let mut first = spec("ep-base", "Paris", "multi", "2026-01-01", vec![support(&pa, &ta, "Alice visited Paris")]);
    first.predicate = "visited".into();
    first.fact_semantics = "episode".into();
    let mut recall = spec("ep-recall", "Paris", "multi", "2026-01-01", vec![support(&pb, &tb, "the Paris trip")]);
    recall.predicate = "visited".into();
    recall.fact_semantics = "episode".into();
    upsert_fact(&mut store, &first).unwrap();
    let r2 = upsert_fact(&mut store, &recall).unwrap();
    assert_eq!(r2.status, "merged", "same-date re-assertion merges into one occurrence: {r2:?}");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1);
    let out = search_facts(&store, &projects(), "Alice visited Paris", "2026-02-01", "", false, 10).unwrap();
    assert_eq!(out.facts.len(), 1);
    assert_eq!(out.facts[0].citations.len(), 2, "both citations reinforced into the single episode");
}

#[test]
fn multi_slot_fifty_writes_keep_exact_duplicate_behavior() {
    // Fifty distinct objects in one shared multi slot all insert; an exact
    // replay of the first write is already_present and mutates nothing.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("m50", "multi-50", "alpha", "2026-01-01"), "Alice uses tool number one. Alice uses tool number fifty.");
    let (pid, text) = passage(&store, "m50");
    let mut first_spec = spec("m50-0", "tool-000", "multi", "2026-01-01", vec![support(&pid, &text, "Alice uses tool number one")]);
    first_spec.predicate = "uses_tool".into();
    let first = upsert_fact(&mut store, &first_spec).unwrap();
    assert_eq!(first.status, "inserted");
    for i in 1..50 {
        let mut s = spec(&format!("m50-{i}"), &format!("tool-{i:03}"), "multi", "2026-01-01", vec![support(&pid, &text, "Alice uses tool number one")]);
        s.predicate = "uses_tool".into();
        let r = upsert_fact(&mut store, &s).unwrap();
        assert_eq!(r.status, "inserted", "distinct object tool-{i:03} must insert, got {r:?}");
    }
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 50);
    let embedding_before: Option<Vec<u8>> = store.conn.query_row("SELECT embedding FROM facts WHERE idempotency_key='m50-0'", [], |r| r.get(0)).unwrap();
    let replay = upsert_fact(&mut store, &first_spec).unwrap();
    assert_eq!(replay.status, "already_present");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 50);
    let embedding_after: Option<Vec<u8>> = store.conn.query_row("SELECT embedding FROM facts WHERE idempotency_key='m50-0'", [], |r| r.get(0)).unwrap();
    assert_eq!(embedding_before, embedding_after, "replay must not mutate the stored embedding");
}

#[test]
fn fact_entity_lookup_uses_object_index() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("idx", "index-check", "alpha", "2026-01-01"), "Alice likes tea.");
    let (pid, text) = passage(&store, "idx");
    let mut tea = spec("idx-tea", "tea", "multi", "2026-01-01", vec![support(&pid, &text, "Alice likes tea")]);
    tea.predicate = "likes".into();
    upsert_fact(&mut store, &tea).unwrap();
    let mut stmt = store.conn.prepare(
        "EXPLAIN QUERY PLAN SELECT fact_id FROM facts WHERE subject_entity_id = ?1 OR object_entity_id = ?1"
    ).unwrap();
    let plan: Vec<String> = stmt.query_map(params!["x"], |r| r.get::<_, String>(3)).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    let joined = plan.join("\n");
    assert!(joined.contains("idx_facts_subject"), "subject lookup must use idx_facts_subject:\n{joined}");
    assert!(joined.contains("idx_facts_object"), "object lookup must use idx_facts_object:\n{joined}");
    assert!(!joined.lines().any(|l| l.contains("SCAN") && l.contains("facts") && !l.contains("USING") && !l.contains("idx")), "no full facts scan:\n{joined}");
}

#[test]
fn object_embedding_cache_deduplicates_misses_and_enforces_cap() {
    // Vectors must satisfy the cache's dimensional validation in both
    // embedder configurations: the real embedder's width when loaded,
    // anything non-empty when validation is inert (no model).
    let dim = crate::embed::model_dim().max(1);
    let cache = Mutex::new(ObjectEmbeddingCache::default());
    let mut batches = Vec::new();
    let mut lookup = |texts: &[String]| {
        cached_object_embeddings(&cache, "recording".into(), texts, |batch| {
            batches.push(batch.to_vec());
            Some(batch.iter().map(|t| vec![t.parse::<f32>().unwrap(); dim]).collect())
        }).unwrap()
    };
    let texts = ["0".into(), "1".into(), "0".into()];
    assert_eq!(lookup(&texts), [vec![0.; dim], vec![1.; dim], vec![0.; dim]]);
    lookup(&texts);
    let fill: Vec<_> = (2..=OBJECT_EMBEDDING_CACHE_CAP).map(|i| i.to_string()).collect();
    lookup(&fill);
    assert_eq!(cache.lock().unwrap().entries.len(), 8192);
    lookup(&texts);
    assert_eq!(batches, [vec!["0".to_string(), "1".into()], fill, vec!["0".into()]]);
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
fn revoked_tag_leaves_no_lexical_or_dense_recall_residue() {
    // Model-agnostic revocation invariant: after revoking the revision that
    // contributed tag `zebra`, the store must answer `zebra` EXACTLY as a
    // clean control store that never ingested the revoked revision at all.
    // Residue is defined as any behavioral difference from that control —
    // lexical, tag-scored or dense — rather than any particular score, so the
    // test holds with and without the real embedder and independently of the
    // dense admission threshold.
    let build_revoked = || {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("ra", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
        imp(&mut store, entry("rb", "b", "alpha", "2026-01-01"), "Alice lives in Paris.");
        let (pa, ta) = passage(&store, "ra");
        let (pb, tb) = passage(&store, "rb");
        let mut fa = spec("res-a", "Paris", "single", "2026-01-01", vec![support(&pa, &ta, "Paris")]);
        fa.tags = vec!["sports".into()];
        upsert_fact(&mut store, &fa).unwrap();
        let mut fb = spec("res-b", "Paris", "single", "2026-01-01", vec![support(&pb, &tb, "Paris")]);
        fb.tags = vec!["zebra".into()];
        assert_eq!(upsert_fact(&mut store, &fb).unwrap().status, "merged");

        // While both revisions are eligible, the contributed tag is a
        // legitimate recall bridge.
        let before = search_facts(&store, &projects(), "zebra", "2026-02-01", "", false, 5).unwrap();
        assert_eq!(before.facts.len(), 1, "eligible tag must recall before revocation: {before:?}");
        assert_eq!(before.facts[0].tags, vec!["sports", "zebra"]);

        revoke(&store, "rb", "alpha").unwrap();
        (_d, store)
    };
    let build_control = || {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("ra", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
        let (pa, ta) = passage(&store, "ra");
        let mut fa = spec("res-a", "Paris", "single", "2026-01-01", vec![support(&pa, &ta, "Paris")]);
        fa.tags = vec!["sports".into()];
        upsert_fact(&mut store, &fa).unwrap();
        (_d, store)
    };
    let (_dr, revoked) = build_revoked();
    let (_dc, control) = build_control();

    // (a) The withdrawn tag is absent from the durable FTS row (invariant
    // content only) and from the caller-visible tag projection, so neither
    // FTS nor lexical tag scoring can match it.
    let fts_hits: i64 = revoked.conn.query_row(
        "SELECT COUNT(*) FROM facts_fts WHERE index_text LIKE '%zebra%'", [], |r| r.get(0),
    ).unwrap();
    assert_eq!(fts_hits, 0, "revoked tag persisted in facts_fts");
    let visible = search_facts(&revoked, &projects(), "sports", "2026-02-01", "", false, 5).unwrap();
    assert_eq!(visible.facts.len(), 1, "surviving tag must still recall: {visible:?}");
    assert_eq!(visible.facts[0].tags, vec!["sports"]);
    assert_eq!(visible.facts[0].object, "Paris");

    // (b) Identical outcome to the clean control store — same status, same
    // fact IDs, objects and visible tags. When no embedder is loaded both
    // must be an empty insufficient_context; with an embedder, any dense
    // noise admission must be identical across the two stores because the
    // visible projection no longer carries the withdrawn tag.
    let after = search_facts(&revoked, &projects(), "zebra", "2026-02-01", "", false, 5).unwrap();
    let reference = search_facts(&control, &projects(), "zebra", "2026-02-01", "", false, 5).unwrap();
    assert_eq!(after.status, reference.status, "revoked store diverges from clean control: {after:?} vs {reference:?}");
    let projection = |out: &crate::facts::FactSearchResponse| -> Vec<(String, String, Vec<String>)> {
        out.facts.iter().map(|f| (f.fact_id.clone(), f.object.clone(), f.tags.clone())).collect()
    };
    assert_eq!(projection(&after), projection(&reference), "revoked store returns different facts than clean control");
    if crate::embed::embed_query("zebra").is_none() {
        assert_eq!(after.status, "insufficient_context");
        assert!(after.facts.is_empty());
        assert_eq!(reference.status, "insufficient_context");
        assert!(reference.facts.is_empty());
    }
}

#[test]
fn conflicted_singleton_reconfirmation_inserts_resolution_boundary() {
    for (object, key) in [("Paris", "r-paris"), ("Berlin", "r-berlin"), ("Rome", "r-rome")] {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("conf", "conflict", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
        imp(&mut store, entry("reso", "resolution", "alpha", "2026-01-02"), "Alice lives in Paris. Alice lives in Berlin. Alice lives in Rome.");
        let (pc, tc) = passage(&store, "conf");
        let (pr, tr) = passage(&store, "reso");
        upsert_fact(&mut store, &spec("c-paris", "Paris", "single", "2026-01-01", vec![support(&pc, &tc, "Alice lives in Paris.")])).unwrap();
        upsert_fact(&mut store, &spec("c-berlin", "Berlin", "single", "2026-01-01", vec![support(&pc, &tc, "Alice lives in Berlin.")])).unwrap();
        let receipt = upsert_fact(&mut store, &spec(key, object, "single", "2026-01-02", vec![support(&pr, &tr, format!("Alice lives in {object}.").as_str())])).unwrap();
        assert_eq!(receipt.status, "inserted", "reconfirming one side of an open conflict must insert a new boundary, not reinforce the conflict");

        let current = search_facts(&store, &projects(), "Alice lives_in", "2026-01-12", "", false, 10).unwrap();
        assert_eq!(current.status, "ok", "conflict must be resolved at the boundary: {current:?}");
        assert_eq!(current.facts.len(), 1);
        assert_eq!(current.facts[0].object, object);
        assert_eq!(current.facts[0].status, "active");

        // Historical truth is immutable: at the conflicted instant the read
        // still surfaces both contradicting beliefs.
        let historical = search_facts(&store, &projects(), "Alice lives_in", "2026-01-01", "", false, 10).unwrap();
        assert_eq!(historical.status, "conflicting_evidence");
        assert_eq!(historical.facts.len(), 2);
    }
}

#[test]
fn unambiguous_active_singleton_reconfirmation_still_merges() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "r");
    upsert_fact(&mut store, &spec("p1", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Paris")])).unwrap();
    let receipt = upsert_fact(&mut store, &spec("p2", "Paris", "single", "2026-01-02", vec![support(&pid, &text, "Paris")])).unwrap();
    assert_eq!(receipt.status, "merged", "ordinary active reconfirmation must keep merging");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1);
}

#[test]
fn same_date_mixed_episode_membership_is_insertion_order_independent() {
    for order in [["mem-1", "epi-1", "mem-2"], ["epi-1", "mem-1", "mem-2"]] {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("r", "a", "alpha", "2026-01-01"), "Alice likes Paris.");
        let (pid, text) = passage(&store, "r");
        let writes = [
            ("mem-1", "membership", "2026-01-01"),
            ("epi-1", "episode", "2026-01-01"),
            ("mem-2", "membership", "2026-01-02"),
        ];
        for key in order {
            let (_, semantics, valid_from) = writes.iter().find(|(k, _, _)| k == &key).unwrap();
            let mut f = spec(key, "Paris", "multi", valid_from, vec![support(&pid, &text, "Paris")]);
            f.fact_semantics = semantics.to_string();
            upsert_fact(&mut store, &f).unwrap();
        }
        assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 2, "order {order:?} must converge on one membership row plus one episode row");
    }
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
fn mixed_episode_membership_never_merges_across_dates() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r", "a", "alpha", "2026-01-01"), "Alice visited Paris.");
    let (id, text) = passage(&store, "r");
    let mut f = spec("bad", "Paris", "multi", "2026-01-01", vec![support(&id, &text, "Paris")]);
    for (card, semantics) in [("single", "episode"), ("single", "membership"), ("multi", "state")] {
        f.slot_cardinality = card.into();
        f.fact_semantics = semantics.into();
        assert!(upsert_fact(&mut store, &f).is_err());
    }
    for (i, semantics) in ["episode", "membership", "episode"].into_iter().enumerate() {
        f.idempotency_key = format!("mixed-{i}");
        f.valid_from = Some(format!("2026-01-0{}", i + 1));
        f.fact_semantics = semantics.into();
        assert_eq!(upsert_fact(&mut store, &f).unwrap().status, "inserted");
    }
}


fn permutations(items: &[&str]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut items = items.to_vec();
    permute(&mut items, 0, &mut out);
    out
}
fn permute(items: &mut Vec<&str>, start: usize, out: &mut Vec<Vec<String>>) {
    if start == items.len() {
        out.push(items.iter().map(|s| s.to_string()).collect());
        return;
    }
    for i in start..items.len() {
        items.swap(start, i);
        permute(items, start + 1, out);
        items.swap(start, i);
    }
}

/// Build the three-write conflict scenario: independent revisions so each
/// write grounds in its own evidence regardless of ingestion order.
fn conflict_scene(store: &mut Store) -> std::collections::HashMap<String, FactWriteSpec> {
    imp(&mut *store, entry("cp1", "cities", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut *store, entry("cb1", "cities", "alpha", "2026-01-01"), "Alice lives in Berlin.");
    imp(&mut *store, entry("cp2", "cities", "alpha", "2026-01-02"), "Alice lives in Paris.");
    let (pp1, tp1) = passage(&*store, "cp1");
    let (pb1, tb1) = passage(&*store, "cb1");
    let (pp2, tp2) = passage(&*store, "cp2");
    let mut out = std::collections::HashMap::new();
    out.insert("jan1paris".to_string(), spec("k-jan1paris", "Paris", "single", "2026-01-01", vec![support(&pp1, &tp1, "Alice lives in Paris")]));
    out.insert("jan1berlin".to_string(), spec("k-jan1berlin", "Berlin", "single", "2026-01-01", vec![support(&pb1, &tb1, "Alice lives in Berlin")]));
    out.insert("jan2paris".to_string(), spec("k-jan2paris", "Paris", "single", "2026-01-02", vec![support(&pp2, &tp2, "Alice lives in Paris")]));
    out
}

fn search_projection(store: &Store, as_of: &str) -> (String, Vec<String>) {
    let hits = search_facts(store, &projects(), "Alice lives_in", as_of, "", false, 10).unwrap();
    let mut objects: Vec<String> = hits.facts.iter().map(|f| format!("{}:{}:{}", f.object, f.status, f.valid_from)).collect();
    objects.sort();
    (hits.status.clone(), objects)
}

fn profile_projection(store: &Store, as_of: &str) -> Vec<String> {
    let out = crate::facts::profile::build_entity_profiles(store, &projects(), "Where does Alice live?", as_of, "", false, 80).unwrap();
    let mut items: Vec<String> = out.entity_profiles.iter()
        .flat_map(|e| e.categories.iter())
        .flat_map(|c| c.items.iter())
        .filter(|i| i.predicate == "lives_in")
        .map(|i| format!("{}:{}", i.object, i.valid_from))
        .collect();
    items.sort();
    items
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

fn spec_full(
    key: &str, subject: &str, predicate: &str, object: &str,
    cardinality: &str, valid_from: &str, supports: Vec<FactSupportInput>,
) -> FactWriteSpec {
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: subject.into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: predicate.into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: cardinality.into(),
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "test".into(),
        tags: Vec::new(), fact_semantics: String::new(), supports,
        support_groups: vec![],
    }
}

#[allow(clippy::too_many_arguments)]
fn write_grounded(store: &mut Store, rev: &str, key: &str, subject: &str, predicate: &str,
                  object: &str, cardinality: &str, valid_from: &str, occurred: &str) -> String {
    let text = format!("{subject} {object}.");
    imp(store, entry(rev, "a", "alpha", occurred), &text);
    let (pid, ptext) = passage(store, rev);
    let s = support(&pid, &ptext, &format!("{subject} {object}"));
    let f = spec_full(key, subject, predicate, object, cardinality, valid_from, vec![s]);
    upsert_fact(store, &f).unwrap().fact_id
}

fn edge(store: &mut Store, from: &str, to: &str, edge_type: &str) -> edges::FactEdgeReceipt {
    edges::upsert_fact_edge(store, &edges::FactEdgeSpec {
        project: "alpha".into(), from_fact_id: from.into(), to_fact_id: to.into(),
        edge_type: edge_type.into(), revision: String::new(),
    }).unwrap()
}

fn fact_statuses(store: &Store, query: &str, as_of: &str, include_archived: bool) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = search_facts(store, &projects(), query, as_of, "", include_archived, 50)
        .unwrap().facts.iter().map(|h| (h.object.clone(), h.status.clone())).collect();
    rows.sort();
    rows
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

fn ranking(store: &mut Store, target: &str, signal: &str) -> feedback::FeedbackReceipt {
    feedback::submit_ranking_feedback(store, "alpha", "fact", target, signal, "", "tester").unwrap()
}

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
    }).unwrap();
    assert_eq!(response.belief_status.as_deref(), Some("active"));

    // Subject+predicate lookup finds the same fact as direct id lookup.
    let by_name = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: None, subject: Some("Alice".into()), predicate: Some("lives_in".into()), query: None,
        as_of: Some("2026-03-01".into()), scope: None,
    }).unwrap();
    assert_eq!(by_name.status, "ok");

    // Oracle-free denial: foreign project callers get the uniform response
    // even though the fact exists.
    let foreign = vec!["beta".to_string()];
    let denied = explain::explain_fact(&store, &foreign, &explain::ExplainRequest {
        fact_id: Some(paris_id.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-03-01".into()), scope: None,
    }).unwrap();
    assert_eq!(denied.status, "not_found_or_ineligible");
    assert!(denied.belief_status.is_none() && denied.assertions.is_empty() && denied.edges.is_empty(),
        "zero metadata leak: {denied:?}");
    // Missing facts are indistinguishable.
    let missing = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some("fact-does-not-exist".into()), subject: None, predicate: None, query: None,
        as_of: Some("2026-03-01".into()), scope: None,
    }).unwrap();
    assert_eq!(missing.status, denied.status);
    assert_eq!(missing.belief_status, denied.belief_status);
}


// ---------- Hardening commit: C2/C3/C4/C5 regression tests ----------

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

/// C5: a legacy assertion-free store at scale resolves a search in bounded
/// time with correct results — the per-fact SQL storm (two roundtrips per
/// fact per read) is eliminated by the shared bulk preload.
#[test]
fn legacy_store_at_scale_searches_without_sql_storm() {
    let (_d, mut store) = test_store();
    // 4,000 legacy facts sharing a small set of passages: 40 revisions x
    // 100 facts each, every fact backed by a span in its revision.
    let fact_count = 4000;
    for batch in 0..40 {
        let rev = format!("scale-r{batch}");
        let text = format!("Batch {batch} notes. ").repeat(4);
        imp(&mut store, entry(&rev, "a", "alpha", "2026-01-01"), &text);
        let (pid, ptext) = passage(&store, &rev);
        for i in 0..100 {
            let needle = format!("Batch {batch}");
            let s = support(&pid, &ptext, &needle);
            let f = spec_full(&format!("scale-k{batch}-{i}"), &format!("Entity{batch}_{i}"), "likes",
                &format!("thing{i}"), "multi", "2026-01-01", vec![s]);
            let fact_id = upsert_fact(&mut store, &f).unwrap().fact_id;
            // Strip assertions: legacy pre-M3.6-C durable shape.
            store.conn.execute(
                "DELETE FROM fact_support_groups WHERE assertion_id IN (SELECT assertion_id FROM fact_assertions WHERE fact_id = ?1)",
                params![fact_id]).unwrap();
            store.conn.execute("DELETE FROM fact_assertions WHERE fact_id = ?1", params![fact_id]).unwrap();
        }
    }
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), fact_count);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_assertions"), 0);

    let start = std::time::Instant::now();
    let out = search_facts(&store, &projects(), "Entity0_0 thing0", "2026-01-15", "", false, 10).unwrap();
    let elapsed = start.elapsed();
    assert!(out.facts.iter().any(|h| h.object == "thing0"), "scale search correct: {:?}", out.facts.len());
    // With per-fact SQL the read issues ~8000 roundtrips (2 per fact) and
    // takes tens of seconds in release; the shared preload keeps it in the
    // low seconds even in unoptimized CI environments.
    assert!(elapsed.as_secs() < 20, "legacy scale read bounded, took {elapsed:?}");
}


// ---------- Hardening commit: C6/C7/C8 regression tests ----------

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
    }).unwrap();
    assert_eq!(unscoped.belief_status.as_deref(), Some("active"), "{unscoped:?}");

    // Scoped read: the prod correction overlays the base — same dominance
    // outcome as search_facts — so explain reports scoped_overridden.
    let scoped = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(base_id.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-02-15".into()), scope: Some("prod".into()),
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
    }).unwrap();
    assert!(hidden.edges.is_empty(), "non-owner sees no edge once an endpoint loses shared evidence: {:?}", hidden.edges);

    // The owner still sees the edge — full diagnostics for their own project.
    let owned = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(f2.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-20".into()), scope: None,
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
    });
    assert!(matches!(result, Err(StoreError::InvalidFact { .. })), "query-only is a 400: {result:?}");
    let partial = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: None, subject: Some("Alice".into()), predicate: None, query: None,
        as_of: Some("2026-01-20".into()), scope: None,
    });
    assert!(matches!(partial, Err(StoreError::InvalidFact { .. })), "incomplete pair is a 400");
}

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
    }).unwrap();
    assert_eq!(response.belief_status.as_deref(), Some("out_of_scope"), "{response:?}");

    // In its own scope the same fact explains normally.
    let response = explain::explain_fact(&store, &projects(), &explain::ExplainRequest {
        fact_id: Some(fact_id), subject: None, predicate: None, query: None,
        as_of: Some("2026-01-15".into()), scope: Some("staging".into()),
    }).unwrap();
    assert_eq!(response.belief_status.as_deref(), Some("active"), "{response:?}");
}


// ---------- R-round regression tests: graph composition, atomicity, scale ----------

fn explain_status(store: &Store, fact_id: &str, as_of: &str) -> String {
    explain::explain_fact(store, &projects(), &explain::ExplainRequest {
        fact_id: Some(fact_id.into()), subject: None, predicate: None,
        query: None, as_of: Some(as_of.into()), scope: None,
    }).unwrap().belief_status.unwrap_or_else(|| "<none>".into())
}

/// Write a fact backed by an already-imported shared passage (scale tests
/// cannot afford one revision per fact).
fn batch_fact(store: &mut Store, pid: &str, ptext: &str, key: &str, subject: &str, object: &str) -> String {
    let s = support(pid, ptext, "Batch");
    let f = spec_full(key, subject, "chainrel", object, "multi", "2026-01-01", vec![s]);
    upsert_fact(store, &f).unwrap().fact_id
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

/// Regression 7: assertion-backed scale — 4,000 singleton assertion-backed
/// facts (assertions intact) project in linear time. Timings printed at
/// 500 / 1,000 / 2,000 / 4,000 for the verification report.
#[test]
fn assertion_backed_scale_projection_stays_linear() {
    let (_d, mut store) = test_store();
    let mut timings: Vec<(usize, std::time::Duration)> = Vec::new();
    let mut written = 0usize;
    for batch in 0..40 {
        let rev = format!("asc-r{batch}");
        let text = format!("Batch {batch} notes. ").repeat(4);
        imp(&mut store, entry(&rev, "a", "alpha", "2026-01-01"), &text);
        let (pid, ptext) = passage(&store, &rev);
        for i in 0..100 {
            let s = support(&pid, &ptext, "Batch");
            let f = spec_full(&format!("asc-k{batch}-{i}"), &format!("ScaleEntity{batch}_{i}"), "likes",
                &format!("thing{i}"), "single", "2026-01-01", vec![s]);
            upsert_fact(&mut store, &f).unwrap();
        }
        written += 100;
        if matches!(written, 500 | 1000 | 2000 | 4000) {
            let start = std::time::Instant::now();
            let snap = crate::facts::query::fact_search_snapshot(&store, &projects(), "ScaleEntity0_0 thing0", "2026-01-15", "", false).unwrap();
            drop(snap);
            let elapsed = start.elapsed();
            timings.push((written, elapsed));
        }
    }
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 4000);
    assert!(count(&store, "SELECT COUNT(*) FROM fact_assertions") >= 4000, "assertions intact");
    for (n, t) in &timings {
        println!("assertion-backed projection timing: {n} facts in {t:?}");
    }
    // Correctness: the target fact is found.
    let out = search_facts(&store, &projects(), "ScaleEntity0_0 thing0", "2026-01-15", "", false, 10).unwrap();
    assert!(out.facts.iter().any(|h| h.object == "thing0"), "scale search correct");
    // Linear budget: quadratic growth at 4,000 (8x the facts vs 500) would be
    // ~64x the 500-fact time; linear is ~8x. Allow generous constant factors
    // but reject quadratic blowup outright.
    let t500 = timings[0].1.as_secs_f64();
    let t4000 = timings[3].1.as_secs_f64();
    assert!(t4000 < 20.0, "absolute bound at 4,000 facts, took {t4000}s");
    if t500 > 0.001 {
        assert!(t4000 / t500 < 40.0, "projection must not blow up quadratically: 500={t500}s 4000={t4000}s");
    }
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
    let initial: HashSet<crate::facts::query::FactSlot> = HashSet::from([
        ("alpha".to_string(), entity_id, "lives_in".to_string())]);
    let rows = crate::facts::query::expand_slots_with_edge_closure(&store, initial, &crate::facts::edges::load_fact_edges(&store).unwrap()).unwrap();
    let ids: HashSet<String> = rows.iter().map(|r| r.fact_id.clone()).collect();
    assert!(ids.contains(&a1), "initial slot loaded");
    assert!(ids.contains(&p1), "depends_on premise loaded");
    assert!(ids.contains(&c1), "incoming corrects loaded");
    assert!(ids.contains(&x1), "contradicts endpoint loaded");
    assert!(!ids.contains(&z1), "related_to never expands the closure");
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
    }).unwrap();
    assert_eq!(response.stale_premise_alerts.len(), 1, "one alert for the superseded premise: {:?}", response.stale_premise_alerts);
    assert_eq!(response.stale_premise_alerts[0].subject, "Alice", "display name not ent- id");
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
    let initial: HashSet<crate::facts::query::FactSlot> = HashSet::from([
        ("alpha".to_string(), x_entity, "chainrel".to_string())]);
    let rows = crate::facts::query::expand_slots_with_edge_closure(&store, initial, &crate::facts::edges::load_fact_edges(&store).unwrap()).unwrap();
    let ids: HashSet<String> = rows.iter().map(|r| r.fact_id.clone()).collect();
    assert!(ids.contains(&a1) && ids.contains(&a2), "both slot siblings load");
    assert!(ids.contains(&chain[0]), "chain head loads: depth 2");
    assert!(ids.contains(&chain[6]), "depth-8 chain node still loads");
    assert!(!ids.contains(&chain[7]), "depth-9 chain node never loads — no sibling depth reset");
    assert!(!ids.contains(&chain[11]), "chain tail never loads");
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

/// N11: exact idempotent replays are pure no-ops over durable content — the
/// mutation generation must not advance, so read caches stay valid.
#[test]
fn idempotent_replays_preserve_mutation_generation() {
    let (_d, mut store) = test_store();
    let a = write_grounded(&mut store, "n11-a", "n11ka", "N11Alice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");
    let b = write_grounded(&mut store, "n11-b", "n11kb", "N11Bob", "lives_in", "Berlin", "single", "2026-01-01", "2026-01-01");

    let mut replay = spec_full("n11ka", "N11Alice", "lives_in", "Paris", "single", "2026-01-01", vec![]);
    // Rebuild the exact original support set for an exact replay.
    let (pid, ptext) = passage(&store, "n11-a");
    replay.supports = vec![support(&pid, &ptext, "N11Alice Paris")];
    let gen_before = store.mutation_gen.get();
    let receipt = upsert_fact(&mut store, &replay).unwrap();
    assert_eq!(receipt.status, "already_present");
    assert_eq!(store.mutation_gen.get(), gen_before, "fact replay did not bump mutation generation");

    edge(&mut store, &a, &b, "depends_on");
    let gen_before = store.mutation_gen.get();
    let receipt = edge(&mut store, &a, &b, "depends_on");
    assert_eq!(receipt.status, "already_present");
    assert_eq!(store.mutation_gen.get(), gen_before, "edge replay did not bump mutation generation");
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

/// Helper: search-visible status of one object in a query, or absence.
fn status_of(store: &Store, query: &str, object: &str, as_of: &str) -> Option<String> {
    search_facts(store, &projects(), query, as_of, "", true, 50)
        .unwrap().facts.iter().find(|h| h.object == object).map(|h| h.status.clone())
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

