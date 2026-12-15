use super::*;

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
    assert!(matches!(upsert_fact(&mut store, &mismatched), Err(StoreError::FactIdempotencyConflict { .. })));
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
    assert!(matches!(upsert_fact(&mut store, &changed), Err(StoreError::FactIdempotencyConflict { .. })), "alias inputs are meaningful idempotency payload");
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

/// No-op preservation consistency across the remaining write surfaces:
/// resolving an existing entity unchanged, a zero-row archive scan and a
/// replayed belief-feedback confirm all leave the mutation generation put.
#[test]
fn no_op_entity_archive_and_confirm_preserve_mutation_generation() {
    let (_d, mut store) = test_store();
    let fact_id = write_grounded(&mut store, "np-a", "npka", "NpAlice", "lives_in", "Paris", "single", "2026-01-01", "2026-01-01");

    // No-op entity resolution: same canonical name and aliases, nothing new.
    let gen_before = store.mutation_gen.get();
    crate::facts::write::resolve_or_create_entity(&mut store, "alpha", "NpAlice", &["npalice-alias".to_string()], "person").unwrap();
    let gen_after_first = store.mutation_gen.get();
    crate::facts::write::resolve_or_create_entity(&mut store, "alpha", "NpAlice", &["npalice-alias".to_string()], "person").unwrap();
    assert_eq!(store.mutation_gen.get(), gen_after_first,
        "second no-op resolution must not bump the generation (first may register the alias)");
    let _ = gen_before;

    // Zero-archive scan: every fact is fresh at this as_of, so nothing moves.
    let gen_before = store.mutation_gen.get();
    let report = crate::facts::lifecycle::archive_stale_facts_in_projects(
        &store,
        &crate::facts::StalenessPolicy { as_of: "2026-01-02".into(), stale_after_days: 3650 },
        &["alpha".to_string()],
    ).unwrap();
    assert_eq!(report.archived, 0, "zero rows archived at a fresh as_of");
    assert_eq!(store.mutation_gen.get(), gen_before, "zero-archive scan did not bump mutation generation");

    // Replayed belief confirm: identical object/valid_from/support evidence
    // folds to an exact already_present replay.
    let (pid, ptext) = passage(&store, "np-a");
    let s = support(&pid, &ptext, "NpAlice Paris");
    let first = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "confirm", None, Some("2026-01-01"), vec![s.clone()], vec![], "test", "tester").unwrap();
    let gen_before = store.mutation_gen.get();
    let replayed = feedback::submit_belief_feedback(
        &mut store, "alpha", &fact_id, "confirm", None, Some("2026-01-01"), vec![s], vec![], "test", "tester").unwrap();
    assert_eq!(replayed.status, "already_present", "exact confirm replay is a no-op: {replayed:?} (first {first:?})");
    assert_eq!(store.mutation_gen.get(), gen_before, "confirm replay did not bump mutation generation");
}



// ---------- Failure-injection atomicity proofs ----------

/// Row counts of every table the fact/edge write paths touch, keyed for
/// stable comparison — the atomicity oracle: after a rolled-back write every
/// count must be byte-identical to the pre-write snapshot.
fn write_table_counts(store: &Store) -> Vec<(&'static str, i64)> {
    [
        "entities", "entity_aliases", "facts", "fact_supports", "fact_assertions",
        "fact_support_groups", "fact_revision_tags", "fact_idempotency_keys", "audit_events",
    ]
    .into_iter()
    .map(|table| (table, count(store, &format!("SELECT COUNT(*) FROM {table}"))))
    .collect()
}

fn install_fail_trigger(store: &Store, trigger: &str, table: &str) {
    store.conn.execute(
        &format!("CREATE TRIGGER {trigger} BEFORE INSERT ON {table} BEGIN SELECT RAISE(FAIL, 'injected failure'); END"),
        [],
    ).unwrap();
}

fn drop_fail_trigger(store: &Store, trigger: &str) {
    store.conn.execute(&format!("DROP TRIGGER {trigger}"), []).unwrap();
}

fn counter_write(key: &str, pid: &str, ptext: &str, object: &str) -> FactWriteSpec {
    let s = support(pid, ptext, "Alice");
    spec_full(key, "Alice", "likes", object, "multi", "2026-01-01", vec![s])
}

/// Simulated SQLite trigger failures on `fact_assertions`, `fact_support_groups`,
/// `facts_fts` (via its content shadow — triggers cannot attach to virtual
/// tables) and `audit_events`: every injected failure must roll the write
/// back atomically — zero partial rows in any write-path table — and the
/// identical write must succeed cleanly once the trigger is dropped.
#[test]
fn write_failure_injection_rolls_back_atomically_and_retry_succeeds() {
    for (trigger, table) in [
        ("fail_assertions", "fact_assertions"),
        ("fail_groups", "fact_support_groups"),
        ("fail_fts", "facts_fts_content"),
        ("fail_audit", "audit_events"),
    ] {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("fi1", "a", "alpha", "2026-01-01"), "Alice likes tea.");
        let (pid, ptext) = passage(&store, "fi1");
        // Baseline write proves the store shape is complete before injection.
        upsert_fact(&mut store, &counter_write("fi-base", &pid, &ptext, "tea")).unwrap();
        let before = write_table_counts(&store);
        assert!(count(&store, "SELECT COUNT(*) FROM fact_assertions") > 0, "assertion rows exist");
        assert!(count(&store, "SELECT COUNT(*) FROM fact_support_groups") > 0, "group rows exist");

        install_fail_trigger(&store, trigger, table);
        let injected = upsert_fact(&mut store, &counter_write("fi-target", &pid, &ptext, "coffee"));
        assert!(injected.is_err(), "{table}: injected failure must error the write");
        drop_fail_trigger(&store, trigger);
        assert_eq!(write_table_counts(&store), before, "{table}: rollback leaves zero partial rows");

        // Retry after trigger removal succeeds completely.
        let retried = upsert_fact(&mut store, &counter_write("fi-target", &pid, &ptext, "coffee")).unwrap();
        assert_eq!(retried.status, "inserted", "{table}: retry succeeds after trigger drop");
        let after = write_table_counts(&store);
        for ((table_name, pre), (_, post)) in before.iter().zip(after.iter()) {
            assert!(post >= pre, "{table}: {table_name} count must never decrease on successful retry");
        }
        assert!(count(&store, "SELECT COUNT(*) FROM facts") == 2, "{table}: exactly one new durable fact");
    }
}

/// The same atomicity proof for the composite edge write: a trigger failure
/// on `fact_edges` rolls back the whole edge transaction, and the retry
/// succeeds after the trigger is dropped.
#[test]
fn edge_write_failure_injection_rolls_back_atomically() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("fe1", "a", "alpha", "2026-01-01"), "Alice likes tea. Bob knows Alice.");
    let (pid, ptext) = passage(&store, "fe1");
    let from = upsert_fact(&mut store, &counter_write("fe-a", &pid, &ptext, "tea")).unwrap().fact_id;
    let to = upsert_fact(&mut store, &counter_write("fe-b", &pid, &ptext, "coffee")).unwrap().fact_id;
    let edges_before = count(&store, "SELECT COUNT(*) FROM fact_edges");
    let audit_before = count(&store, "SELECT COUNT(*) FROM audit_events");

    install_fail_trigger(&store, "fail_edges", "fact_edges");
    let injected = edges::upsert_fact_edge(&mut store, &edges::FactEdgeSpec {
        project: "alpha".into(), from_fact_id: from.clone(), to_fact_id: to.clone(),
        edge_type: "depends_on".into(), revision: String::new(),
    });
    assert!(injected.is_err(), "injected failure must error the edge write");
    drop_fail_trigger(&store, "fail_edges");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_edges"), edges_before, "zero partial edge rows");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM audit_events"), audit_before, "zero partial edge audit rows");

    let retried = edges::upsert_fact_edge(&mut store, &edges::FactEdgeSpec {
        project: "alpha".into(), from_fact_id: from, to_fact_id: to,
        edge_type: "depends_on".into(), revision: String::new(),
    }).unwrap();
    assert!(!retried.edge_id.is_empty(), "retry succeeds after trigger drop");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_edges"), edges_before + 1);
}



fn install_entity_mutation_guards(store: &Store) {
    for sql in [
        "CREATE TRIGGER guard_entities_update BEFORE UPDATE ON entities BEGIN SELECT RAISE(ABORT, 'entities mutated'); END",
        "CREATE TRIGGER guard_entities_insert BEFORE INSERT ON entities BEGIN SELECT RAISE(ABORT, 'entities mutated'); END",
        "CREATE TRIGGER guard_aliases_insert BEFORE INSERT ON entity_aliases BEGIN SELECT RAISE(ABORT, 'aliases mutated'); END",
        "CREATE TRIGGER guard_aliases_update BEFORE UPDATE ON entity_aliases BEGIN SELECT RAISE(ABORT, 'aliases mutated'); END",
    ] {
        store.conn.execute(sql, []).expect("install entity mutation guard");
    }
}


fn drop_entity_mutation_guards(store: &Store) {
    for name in ["guard_entities_update", "guard_entities_insert", "guard_aliases_insert", "guard_aliases_update"] {
        store.conn.execute(&format!("DROP TRIGGER IF EXISTS {name}"), []).unwrap();
    }
}


fn last_seen(store: &Store, entity_id: &str) -> String {
    store.conn.query_row("SELECT last_seen_at FROM entities WHERE entity_id = ?1", rusqlite::params![entity_id], |r| r.get(0)).unwrap()
}


#[test]
fn exact_replay_preserves_durable_entity_state() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "r1");
    let f = spec("replay-guard", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    let first = upsert_fact(&mut store, &f).unwrap();
    assert_eq!(first.status, "inserted");
    let entities_before = count(&store, "SELECT COUNT(*) FROM entities");
    let subject_seen_before = last_seen(&store, &first.subject_entity_id);

    install_entity_mutation_guards(&store);
    let gen_before = store.mutation_gen.get();
    // The replay must succeed with zero entity writes: any UPDATE on entities
    // or INSERT into entities/entity_aliases aborts the transaction here.
    let replay = upsert_fact(&mut store, &f).expect("exact replay must be side-effect-free");
    drop_entity_mutation_guards(&store);
    assert_eq!(replay.status, "already_present");
    assert_eq!(replay.fact_id, first.fact_id);
    assert_eq!(replay.subject_entity_id, first.subject_entity_id);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM entities"), entities_before, "no new entities");
    assert_eq!(last_seen(&store, &first.subject_entity_id), subject_seen_before, "last_seen_at untouched");
    assert_eq!(store.mutation_gen.get(), gen_before, "exact replay must not advance mutation generation");
}


#[test]
fn replay_after_subject_alias_becomes_ambiguous() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "r1");
    // Establish canonical entity "Alice Smith" carrying alias "Alice".
    let mut setup = spec("setup-canonical", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    setup.subject = "Alice Smith".into();
    setup.subject_aliases = vec!["Alice".into()];
    let setup_receipt = upsert_fact(&mut store, &setup).unwrap();
    let smith_id = setup_receipt.subject_entity_id.clone();
    // The replayed fact names subject "Alice": with exactly one alias owner
    // it resolves to Alice Smith.
    let mut key_fact = spec("ambiguous-subject-replay", "London", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    key_fact.subject = "Alice".into();
    key_fact.subject_aliases = vec![];
    key_fact.object_text = "London".into();
    let original = upsert_fact(&mut store, &key_fact).unwrap();
    assert_eq!(original.subject_entity_id, smith_id, "unique alias owner resolves to Alice Smith");
    // Alias churn: a second entity now also carries alias "Alice".
    let mut garcia = spec("setup-garcia", "Rome", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    garcia.subject = "Alice Garcia".into();
    garcia.subject_aliases = vec!["Alice".into()];
    upsert_fact(&mut store, &garcia).unwrap();
    let entities_before = count(&store, "SELECT COUNT(*) FROM entities");

    install_entity_mutation_guards(&store);
    let replay = upsert_fact(&mut store, &key_fact).expect("replay survives alias ambiguity");
    drop_entity_mutation_guards(&store);
    assert_eq!(replay.status, "already_present");
    assert_eq!(replay.fact_id, original.fact_id);
    assert_eq!(replay.subject_entity_id, smith_id, "receipt echoes the stored stable attribution, not fresh ambiguous resolution");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM entities"), entities_before, "ambiguous replay creates zero entities");
}


#[test]
fn replay_after_object_alias_becomes_ambiguous() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice moved to Springfield.");
    let (pid, text) = passage(&store, "r1");
    // Canonical object entity "Springfield Illinois" carrying alias "Springfield".
    let mut setup = spec_scoped_object("setup-object", "Springfield Illinois", Some("Springfield Illinois"), "single", "2026-01-01", "", vec![support(&pid, &text, "Alice moved to Springfield")]);
    setup.object_entity_aliases = vec!["Springfield".into()];
    let setup_receipt = upsert_fact(&mut store, &setup).unwrap();
    let illinois_id = setup_receipt.object_entity_id.clone().expect("object entity");
    // The replayed fact names object entity "Springfield": one alias owner.
    let mut key_fact = spec_scoped_object("ambiguous-object-replay", "Springfield", Some("Springfield"), "single", "2026-01-01", "", vec![support(&pid, &text, "Alice moved to Springfield")]);
    key_fact.object_entity_aliases = vec![];
    let original = upsert_fact(&mut store, &key_fact).unwrap();
    assert_eq!(original.object_entity_id.as_deref(), Some(illinois_id.as_str()));
    // Alias churn on the object side.
    let mut other = spec_scoped_object("setup-object-other", "Springfield Missouri", Some("Springfield Missouri"), "single", "2026-01-01", "", vec![support(&pid, &text, "Alice moved to Springfield")]);
    other.object_entity_aliases = vec!["Springfield".into()];
    upsert_fact(&mut store, &other).unwrap();
    let entities_before = count(&store, "SELECT COUNT(*) FROM entities");

    install_entity_mutation_guards(&store);
    let replay = upsert_fact(&mut store, &key_fact).expect("replay survives object alias ambiguity");
    drop_entity_mutation_guards(&store);
    assert_eq!(replay.status, "already_present");
    assert_eq!(replay.object_entity_id.as_deref(), Some(illinois_id.as_str()), "object attribution stable");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM entities"), entities_before, "ambiguous object replay creates zero entities");
}


#[test]
fn replay_after_additional_canonical_entities_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restart-replay.db");
    let (first_id, first_subject, first_slot);
    {
        let mut store = Store::open(&path).unwrap();
        imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
        let (pid, text) = passage(&store, "r1");
        let f = spec("restart-stable", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
        let first = upsert_fact(&mut store, &f).unwrap();
        first_id = first.fact_id.clone();
        first_subject = first.subject_entity_id.clone();
        first_slot = first.claim_slot.clone();
        // Entity churn: several unrelated canonical entities join the project.
        for (key, name) in [("extra-1", "Bob"), ("extra-2", "Carol"), ("extra-3", "Alicia")] {
            let mut extra = spec(key, "Rome", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
            extra.subject = name.into();
            extra.subject_aliases = vec![];
            upsert_fact(&mut store, &extra).unwrap();
        }
    }
    // Reopen the store: resolution caches and in-memory state must not matter.
    let mut store = Store::open(&path).unwrap();
    let (pid, text) = passage(&store, "r1");
    let f = spec("restart-stable", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    let entities_before = count(&store, "SELECT COUNT(*) FROM entities");
    install_entity_mutation_guards(&store);
    let replay = upsert_fact(&mut store, &f).expect("replay after restart");
    drop_entity_mutation_guards(&store);
    assert_eq!(replay.status, "already_present");
    assert_eq!(replay.fact_id, first_id);
    assert_eq!(replay.subject_entity_id, first_subject, "attribution stable across restart");
    assert_eq!(replay.claim_slot, first_slot, "claim slot stable across restart");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM entities"), entities_before);
}


#[test]
fn replay_after_enriched_merge() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("r2", "b", "alpha", "2026-01-02"), "Alice lives in Paris, confirmed.");
    let (p1, t1) = passage(&store, "r1");
    let (p2, t2) = passage(&store, "r2");
    let first_spec = spec("merge-base", "Paris", "single", "2026-01-01", vec![support(&p1, &t1, "Alice lives in Paris")]);
    let first = upsert_fact(&mut store, &first_spec).unwrap();
    assert_eq!(first.status, "inserted");
    // A duplicate write with additional supporting evidence folds in.
    let dup_spec = spec("merge-enricher", "Paris", "single", "2026-01-01", vec![support(&p2, &t2, "Alice lives in Paris")]);
    let merged = upsert_fact(&mut store, &dup_spec).unwrap();
    assert_eq!(merged.status, "merged");
    assert_eq!(merged.fact_id, first.fact_id);

    install_entity_mutation_guards(&store);
    // Both the original key and the merging key replay side-effect-free.
    let replay_original = upsert_fact(&mut store, &first_spec).expect("original key replay");
    let replay_merger = upsert_fact(&mut store, &dup_spec).expect("merging key replay");
    drop_entity_mutation_guards(&store);
    assert_eq!(replay_original.status, "already_present");
    assert_eq!(replay_original.fact_id, first.fact_id);
    assert_eq!(replay_merger.status, "already_present");
    assert_eq!(replay_merger.fact_id, first.fact_id, "merging key maps to the folded fact");
    assert_eq!(replay_merger.subject_entity_id, first.subject_entity_id);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 1, "no duplicate resurrection");
}

fn legacy_literal_receipt_fixture(store: &mut Store) -> FactWriteSpec {
    imp(store, entry("legacy-literal", "a", "alpha", "2026-01-01"), "Alice likes coffee.");
    let (pid, text) = passage(store, "legacy-literal");
    let original = spec_full("legacy-literal-key", "Alice", "likes", "coffee", "multi", "2026-01-01",
        vec![support(&pid, &text, "Alice likes coffee")]);
    let receipt = upsert_fact(store, &original).unwrap();
    assert_eq!(receipt.object_entity_id, None);
    assert_eq!(store.conn.execute(
        "DELETE FROM fact_idempotency_keys WHERE project = ?1 AND idempotency_key = ?2",
        params![original.project, original.idempotency_key],
    ).unwrap(), 1);
    original
}

#[test]
fn legacy_replay_unknown_object_rejected() {
    let (_dir, mut store) = test_store();
    let mut replay = legacy_literal_receipt_fixture(&mut store);
    replay.object_entity = Some("PreviouslyUnknown".into());
    assert!(matches!(upsert_fact(&mut store, &replay), Err(StoreError::FactIdempotencyConflict { .. })));
    assert_eq!(count(&store, "SELECT COUNT(*) FROM entities WHERE canonical_name = 'PreviouslyUnknown'"), 0);
}

#[test]
fn legacy_replay_rejection_preserves_original_receipt() {
    let (_dir, mut store) = test_store();
    let original = legacy_literal_receipt_fixture(&mut store);
    let mut replay = original.clone();
    replay.object_entity = Some("PreviouslyUnknown".into());
    assert!(matches!(upsert_fact(&mut store, &replay), Err(StoreError::FactIdempotencyConflict { .. })));
    let receipt_rows = |store: &Store| -> usize {
        store.conn.query_row(
            "SELECT COUNT(*) FROM fact_idempotency_keys WHERE project = ?1 AND idempotency_key = ?2",
            params![original.project, original.idempotency_key], |row| row.get(0),
        ).unwrap()
    };
    assert_eq!(receipt_rows(&store), 0);
    let receipt = upsert_fact(&mut store, &original).unwrap();
    assert_eq!(receipt.status, "already_present");
    assert_eq!(receipt.object_entity_id, None);
    assert_eq!(receipt_rows(&store), 1);
}
