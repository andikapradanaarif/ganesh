mod isolation_tests {
    use crate::store::*;
    use rusqlite::params;
    use crate::types::ManifestEntry;

    pub(crate) fn entry(revision: &str, article: &str, project: &str, supersedes: Option<&str>) -> ManifestEntry {
        ManifestEntry {
            article_id: article.into(), title: article.into(), pageid: 0, revision: revision.into(),
            revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
            license_url: String::new(), permission: "t".into(), retrieved: String::new(),
            bytes: 10, sha256: String::new(), file: String::new(), family: String::new(),
            effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
            author: "a".into(), source_type: "rfc".into(), project: project.into(),
            scope: String::new(), authority: 0, supersedes: supersedes.map(String::from),
            supersede_mode: if supersedes.is_some() { "full".into() } else { String::new() },
            claim_key: String::new(), audience: String::new(), supports: vec![],
        }
    }
    pub(crate) fn imp(store: &mut Store, mut e: ManifestEntry, text: &str) {
        e.sha256 = crate::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).expect("import");
    }

    #[test]
    fn import_rejects_revision_id_separator_and_control_chars() {
        for revision in ["bad#rev", "bad\nrev", "bad\trev"] {
            let mut store = mem_store();
            let text = "boundary validation text";
            let mut e = entry(revision, "guard-article", "alpha", None);
            e.sha256 = crate::citation::sha256_hex(text.as_bytes());
            e.bytes = text.len() as u64;
            let err = store.import_snapshot(&e, text.as_bytes()).expect_err("invalid revision id must be rejected");
            assert!(matches!(err, StoreError::InvalidRevisionId { .. }), "wrong error: {err:?}");
        }
        let mut store = mem_store();
        imp(&mut store, entry("good-rev_123", "guard-article", "alpha", None), "boundary validation text");
    }

    fn mem_store() -> Store {
        let path = std::env::temp_dir().join(format!("ganesh-isotest-{}-{}.db", std::process::id(), uuid_simple()));
        let _ = std::fs::remove_file(&path);
        Store::open(&path).expect("mem")
    }
    fn uuid_simple() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64
    }

    #[test]
    fn transitive_supersession_survives_intermediate_revocation() {
        let mut store = mem_store();
        imp(&mut store, entry("r1", "a", "alpha", None), "v1 text");
        imp(&mut store, entry("r2", "a", "alpha", Some("r1")), "v2 text");
        imp(&mut store, entry("r3", "a", "alpha", Some("r2")), "v3 text");
        let projects = vec!["alpha".to_string()];
        let elig = eligible_revisions(&store, &projects, "", "").expect("eligible revisions");
        assert!(elig.contains_key("r3") && !elig.contains_key("r1") && !elig.contains_key("r2"), "head only before revoke");
        revoke(&store, "r2", "alpha").expect("revoke");
        let elig = eligible_revisions(&store, &projects, "", "").expect("eligible revisions");
        assert!(elig.contains_key("r3"), "r3 still live");
        assert!(!elig.contains_key("r1"), "r1 must NOT resurrect after intermediate revocation");
    }

    #[test]
    fn partial_intermediate_chain_stops_at_scope_boundary() {
        // r1 broad unscoped; r2 PARTIAL staging correction; r3 full correction
        // scoped staging (the owner-UI default path). Production reads must
        // keep r1: r2 only ever replaced r1 within staging, so the chain can
        // never reach production content.
        let mut store = mem_store();
        imp(&mut store, entry("r1", "a", "alpha", None), "manual approval everywhere");
        let mut e2 = entry("r2", "a", "alpha", Some("r1"));
        e2.supersede_mode = "partial".into();
        e2.scope = "staging".into();
        imp(&mut store, e2, "staging correction");
        let mut e3 = entry("r3", "a", "alpha", Some("r2"));
        e3.scope = "staging".into();
        imp(&mut store, e3, "staging correction v2");
        let projects = vec!["alpha".to_string()];
        let prod = eligible_revisions(&store, &projects, "", "production").expect("eligible revisions");
        assert!(prod.contains_key("r1"), "production must keep r1 — partial intermediate never governed it");
        let staging = eligible_revisions(&store, &projects, "", "staging").expect("eligible revisions");
        assert!(staging.contains_key("r3") && !staging.contains_key("r1") && !staging.contains_key("r2"),
            "staging reads see only the chain head r3, got {:?}", staging.keys().collect::<Vec<_>>());
    }

    #[test]
    fn revoked_intermediate_full_chain_still_retires_original() {
        // r1 <- r2(full) <- r3(full), then r2 revoked: r1 must stay retired.
        let mut store = mem_store();
        imp(&mut store, entry("r1", "a", "alpha", None), "v1");
        imp(&mut store, entry("r2", "a", "alpha", Some("r1")), "v2");
        imp(&mut store, entry("r3", "a", "alpha", Some("r2")), "v3");
        revoke(&store, "r2", "alpha").expect("revoke");
        let projects = vec!["alpha".to_string()];
        let elig = eligible_revisions(&store, &projects, "", "").expect("eligible revisions");
        assert!(elig.contains_key("r3"), "r3 live");
        assert!(!elig.contains_key("r1"), "r1 must NOT resurrect after intermediate revocation");
    }

    #[test]
    fn deleted_intermediate_tombstone_keeps_original_retired() {
        // r1 <- r2 <- r3 (all full); purging intermediate r2 must NOT
        // resurrect r1 — the tombstone preserves linkage so live head r3
        // still retires the line.
        let mut store = mem_store();
        imp(&mut store, entry("r1", "a", "alpha", None), "v1");
        imp(&mut store, entry("r2", "a", "alpha", Some("r1")), "v2");
        imp(&mut store, entry("r3", "a", "alpha", Some("r2")), "v3");
        delete_revision(&store, "r2").expect("purge r2");
        let projects = vec!["alpha".to_string()];
        let elig = eligible_revisions(&store, &projects, "", "").expect("eligible revisions");
        assert!(elig.contains_key("r3"), "r3 live");
        assert!(!elig.contains_key("r1"), "r1 must NOT resurrect after intermediate purge");
        // and the tombstone must not itself become visible/eligible
        assert!(!elig.contains_key("r2"), "tombstone is linkage, never a candidate");
    }

    #[test]
    fn superseded_citation_opens_with_marker() {
        // Genuine end-to-end citation behavior: citation rows are created at
        // import; opening a citation to a superseded revision must resolve
        // (supersession never blocks) with the historical marker set.
        let mut store = mem_store();
        imp(&mut store, entry("r1", "a", "alpha", None), "version one text passage");
        imp(&mut store, entry("r2", "a", "alpha", Some("r1")), "version two text passage");
        // find the citation token for an r1 passage
        let token: Option<String> = store.conn.query_row(
            "SELECT c.token FROM citations c JOIN passages p ON c.passage_id = p.id WHERE p.revision = 'r1' LIMIT 1",
            params![], |row| row.get(0),
        ).ok();
        let token = token.expect("citation rows are created at import");
        let opened = store.open_citation(&token, "alpha").expect("open");
        let opened = opened.expect("superseded citation must still resolve");
        assert!(opened.superseded, "superseded marker must be set");
        assert_eq!(opened.revision, "r1");
    }

    #[test]
    fn deletion_authority_ignores_revocation_and_grants() {
        // Withdrawn (revoked everywhere) revisions remain deletable by their
        // owner: authority keys on ownership, so revocation does not deadlock
        // retention compliance.
        let mut store = mem_store();
        imp(&mut store, entry("r1", "alpha-art", "alpha", None), "alpha content");
        revoke(&store, "r1", "alpha").expect("revoke");
        let owners = vec!["alpha".to_string()];
        let (total, non_owned) = source_deletion_authority(&store, "alpha-art", &owners);
        assert_eq!((total, non_owned), (1, 0), "owner keeps deletion authority over withdrawn material");
        // A beta caller — even one the source was shared with via audience —
        // has no deletion authority over alpha's revision.
        let beta = vec!["beta".to_string()];
        let (_, non_owned_beta) = source_deletion_authority(&store, "alpha-art", &beta);
        assert_eq!(non_owned_beta, 1, "recipient of shared material must not be able to delete it");
    }

    #[test]
    fn self_support_never_grounds() {
        let mut store = mem_store();
        let mut e = entry("c1", "a", "alpha", None);
        e.supports = vec!["c1".to_string()];
        imp(&mut store, e, "self support claim");
        let projects = vec!["alpha".to_string()];
        let elig = eligible_revisions(&store, &projects, "", "").expect("eligible revisions");
        assert!(!elig.contains_key("c1"), "self-support must fail closed");
    }

    #[test]
    fn chain_ancestors_follow_full_and_partial_and_tombstone_links() {
        let mut store = mem_store();
        // The reviewer's exact shape: broad r1, partial-staging r2, full r3.
        let mut e2 = entry("chain-r2", "a", "alpha", Some("chain-r1"));
        e2.supersede_mode = "partial".into();
        e2.scope = "staging".into();
        imp(&mut store, entry("chain-r1", "a", "alpha", None), "v1");
        imp(&mut store, e2, "v2");
        imp(&mut store, entry("chain-r3", "a", "alpha", Some("chain-r2")), "v3");
        let anc = chain_ancestors(&store).expect("chain ancestors");
        assert!(anc["chain-r3"].contains("chain-r2") && anc["chain-r3"].contains("chain-r1"), "transitive closure reaches the root");
        assert!(anc["chain-r2"].contains("chain-r1") && !anc["chain-r2"].contains("chain-r3"), "ancestry is directional");
        assert!(!anc.contains_key("chain-r1"), "the root itself has no ancestors");

        // Deleting the intermediate must not break lineage — tombstones carry it.
        delete_revision(&store, "chain-r2").expect("delete intermediate");
        let anc = chain_ancestors(&store).expect("chain ancestors");
        assert!(anc["chain-r3"].contains("chain-r1"), "tombstone linkage preserves transitive ancestry across deletion");
        assert!(anc["chain-r3"].contains("chain-r2"), "the purged intermediate remains visible to lineage");

        // Unchained revisions simply have no entry — callers default to empty.
        imp(&mut store, entry("solo-r1", "b", "alpha", None), "solo");
        let anc = chain_ancestors(&store).expect("chain ancestors");
        assert!(!anc.contains_key("solo-r1"), "unchained revisions have no lineage");
    }

    #[test]
    fn chain_ancestors_branching_corrections_share_ancestor_but_not_each_other() {
        let mut store = mem_store();
        // Branching history: r2 and r3 are INDEPENDENT corrections of r1 —
        // neither descends from the other. This is the shape root-only
        // grouping collapsed into one false-negative position.
        imp(&mut store, entry("branch-r1", "a", "alpha", None), "v1");
        imp(&mut store, entry("branch-r2", "a", "alpha", Some("branch-r1")), "v2");
        imp(&mut store, entry("branch-r3", "a", "alpha", Some("branch-r1")), "v3");
        let anc = chain_ancestors(&store).expect("chain ancestors");
        assert!(anc["branch-r2"].contains("branch-r1"), "r2 descends from r1");
        assert!(anc["branch-r3"].contains("branch-r1"), "r3 descends from r1");
        assert!(!anc["branch-r2"].contains("branch-r3"), "branches are NOT lineally related — r2 does not descend from r3");
        assert!(!anc["branch-r3"].contains("branch-r2"), "branches are NOT lineally related — r3 does not descend from r2");
    }
}

// ---- generation-keyed dense cache invalidation (issue #228) ----------------
#[cfg(test)]
mod dense_cache_tests {
    use crate::store::Store;

    fn mem_store() -> Store {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("ganesh-dcachetest-{}-{nanos}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Store::open(&path).expect("mem")
    }

    fn cache_fresh_token(store: &Store) -> (u64, i64) {
        // Force a (re)build and return the token the cache committed to.
        let m = store.dense_matrix();
        m.as_ref().map(|x| x.token).expect("dense matrix builds even with zero rows")
    }

    #[test]
    fn dense_cache_invalidates_on_every_content_mutation() {
        let mut store = mem_store();
        let entry = |rev: &str, art: &str, proj: &str| crate::types::ManifestEntry {
            article_id: art.into(), title: format!("{art} t"), pageid: 0, revision: rev.into(),
            revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
            license_url: String::new(), permission: "t".into(), retrieved: String::new(),
            bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
            effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
            author: "a".into(), source_type: "rfc".into(), project: proj.into(),
            scope: String::new(), authority: 1, supersedes: None, supersede_mode: String::new(),
            claim_key: String::new(), audience: String::new(), supports: vec![],
        };
        let imp = |store: &mut Store, rev: &str, art: &str, proj: &str, text: &str| {
            let mut e = entry(rev, art, proj);
            e.sha256 = crate::citation::sha256_hex(text.as_bytes());
            e.bytes = text.len() as u64;
            store.import_snapshot(&e, text.as_bytes()).expect("import");
        };

        // Baseline: the cache builds and commits to a token.
        let t0 = cache_fresh_token(&store);
        // A second read is a hit: same token, no rebuild.
        assert_eq!(cache_fresh_token(&store), t0, "unmutated reads must hit the cache");

        // 1. import invalidates.
        imp(&mut store, "dc-r1", "dc-a", "alpha", "dense cache alpha body text");
        let t1 = cache_fresh_token(&store);
        assert_ne!(t1, t0, "import must invalidate the dense cache");
        assert!(t1.0 > t0.0, "mutation generation must advance");
        assert_eq!(cache_fresh_token(&store), t1, "post-import steady state hits again");

        // 2. owner-correction-shaped import (superseding write) invalidates.
        imp(&mut store, "dc-r1c", "dc-a", "alpha", "corrected dense cache alpha body text");
        assert_ne!(cache_fresh_token(&store), t1, "correction import must invalidate");
        let t2 = cache_fresh_token(&store);

        // 3. revoke invalidates.
        crate::store::revoke(&store, "dc-r1c", "alpha").expect("revoke");
        assert_ne!(cache_fresh_token(&store), t2, "revoke must invalidate");
        let t3 = cache_fresh_token(&store);

        // 4. delete_revision invalidates.
        crate::store::delete_revision(&store, "dc-r1c").expect("delete revision");
        assert_ne!(cache_fresh_token(&store), t3, "delete_revision must invalidate");
        let t4 = cache_fresh_token(&store);

        // 5. delete_source invalidates.
        crate::store::delete_source(&store, "dc-a", "tester").expect("delete source");
        assert_ne!(cache_fresh_token(&store), t4, "delete_source must invalidate");
        let t5 = cache_fresh_token(&store);

        // 6. rebuild_index invalidates.
        imp(&mut store, "dc-r2", "dc-b", "public", "public dense cache body text");
        let t6pre = cache_fresh_token(&store);
        store.rebuild_index().expect("rebuild");
        let t6 = cache_fresh_token(&store);
        assert_ne!(t6, t6pre, "rebuild_index must invalidate");
        assert_ne!(t6, t5);

        // Deleted content must never surface in the cached matrix: after purging
        // dc-c's only revision, no cached row may reference it.
        imp(&mut store, "dc-r3", "dc-c", "alpha", "third revision alpha body text");
        crate::store::delete_revision(&store, "dc-r3").expect("purge");
        let rows: Vec<String> = {
            let m = store.dense_matrix();
            m.as_ref().map(|x| x.rows.iter().map(|(pid, _, _, _)| pid.clone()).collect()).unwrap_or_default()
        };
        assert!(
            !rows.iter().any(|pid| pid.starts_with("dc-r3#")),
            "purged revision passages must never appear in the cached matrix: {rows:?}"
        );
    }

    #[test]
    fn dense_cache_invalidates_on_external_connection_mutation() {
        // PRAGMA data_version is the other half of the validity token: a
        // commit through a DIFFERENT connection on the same database file
        // must invalidate even though this connection's mutation generation
        // never moved — operator tooling and multi-process writers are real.
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("ganesh-dcext-{}-{nanos}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).expect("mem");
        let t0 = cache_fresh_token(&store);
        assert_eq!(cache_fresh_token(&store), t0, "control: unmutated hits");
        // External connection writes a content row directly.
        let ext = rusqlite::Connection::open(&path).expect("external connection");
        ext.execute(
            "INSERT INTO audit_events (ts, event, revision, detail) VALUES ('2026-01-01', 'probe', 'ext-r1', 'external write')",
            [],
        )
        .expect("external insert");
        drop(ext);
        let t1 = cache_fresh_token(&store);
        assert_ne!(t1, t0, "external-connection commit must invalidate via data_version");
        assert_eq!(t1.0, t0.0, "local generation does not move for external writes — the data version carries it");
        assert!(t1.1 != t0.1, "PRAGMA data_version must advance after an external commit");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn comma_project_names_are_rejected() {
        use super::isolation_tests::entry;
        use crate::store::StoreError;
        let mut store = mem_store();
        let text = "comma project validation text";
        let mut e = entry("comma-guard-r1", "comma-guard-article", "bad,project", None);
        e.sha256 = crate::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        let err = store.import_snapshot(&e, text.as_bytes()).expect_err("comma project rejected");
        assert!(matches!(err, StoreError::InvalidProjectName { .. }), "wrong error: {err:?}");
    }

    #[test]
    fn citation_projects_are_exact_sequence_not_csv() {
        use super::isolation_tests::{entry, imp};
        let mut store = mem_store();
        let mut e = entry("exact-list-r1", "exact-list-article", "alpha", None);
        e.audience = "beta".into();
        imp(&mut store, e, "exact project list citation evidence");
        let token = crate::citation::token_for("exact-list-r1#p1");
        let beta = vec!["public".to_string(), "beta".to_string()];
        let public = vec!["public".to_string()];
        assert!(store.open_citation_for_projects(&token, &beta).expect("open").is_some());
        assert!(store.open_citation_for_projects(&token, &public).expect("public open").is_none());
    }

    #[test]
    fn broken_supports_table_fails_closed_everywhere() {
        use super::isolation_tests::{entry, imp};
        use crate::store::eligible_revisions;
        let mut store = mem_store();
        imp(&mut store, entry("failclosed-r1", "failclosed-article", "public", None), "fail closed storage evidence");
        let token = crate::citation::token_for("failclosed-r1#p1");
        let projects = vec!["public".to_string()];
        assert!(store.open_citation_for_projects(&token, &projects).expect("control open").is_some());
        store.conn.execute("DROP TABLE supports", []).expect("drop supports");
        assert!(eligible_revisions(&store, &projects, "2026-12-01", "").is_err(), "eligibility must Err, never degrade to grounded/public");
        assert!(store.open_citation_for_projects(&token, &projects).is_err(), "citation opening must Err, never fall back to access");
    }

}


/// group_size additive migration: a store written before the column existed
/// gains it in place with exact per-group cardinalities backfilled — never a
/// blanket default that would break legitimate multi-span groups.
#[test]
fn group_size_migration_backfills_exact_cardinalities() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("mig.db");
    let store = crate::store::Store::open(&db).unwrap();
    // Seeding bypasses referential enforcement: the migration under test is
    // shape-only and does not depend on the full revision chain existing.
    store.conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    // Seed rows as the current schema writes them, then drop the column to
    // simulate the pre-migration durable shape.
    store.conn.execute(
        "INSERT INTO fact_assertions (assertion_id, fact_id, project, scope, claim_slot, subject_entity_id, predicate, object_text, object_entity_id, slot_cardinality, fact_semantics, valid_from, valid_from_epoch, authority, tags, extractor_id, created_at)
         VALUES ('a1', 'f1', 'alpha', '', 'slot', 'subj', 'pred', 'obj', NULL, 'multi', 'membership', '2026-01-01', 0, 0, '[]', 'test', '2026-01-01')", []).unwrap();
    store.conn.execute("INSERT INTO passages (id, revision, seq, section, text) VALUES ('p1', 'r1', 1, '', 'x')", []).unwrap_or_else(|e| panic!("passage insert: {e}"));
    for (gid, pid, seq) in [("a1-g0", "p1", 1), ("a1-g0", "p1", 2)] {
        store.conn.execute(
            "INSERT INTO fact_support_groups (group_id, assertion_id, passage_id, span_start, span_end, span_digest, group_size) VALUES (?1, 'a1', ?2, ?3, ?4, 'x', 2)",
            rusqlite::params![gid, pid, seq, seq + 1]).unwrap();
    }
    store.conn.execute("ALTER TABLE fact_support_groups DROP COLUMN group_size", []).unwrap();
    drop(store);
    // Reopening migrates in place: column added and backfilled per group.
    let store = crate::store::Store::open(&db).unwrap();
    let size: i64 = store.conn.query_row(
        "SELECT DISTINCT group_size FROM fact_support_groups WHERE group_id = 'a1-g0'", [], |r| r.get(0)).unwrap();
    assert_eq!(size, 2, "backfilled cardinality, not blanket default");
}
