mod isolation_tests {
    use crate::store::*;
    use rusqlite::params;
    use crate::types::ManifestEntry;

    fn entry(revision: &str, article: &str, project: &str, supersedes: Option<&str>) -> ManifestEntry {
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
    fn imp(store: &mut Store, mut e: ManifestEntry, text: &str) {
        e.sha256 = crate::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).expect("import");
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
        let elig = eligible_revisions(&store, &projects, "", "");
        assert!(elig.contains_key("r3") && !elig.contains_key("r1") && !elig.contains_key("r2"), "head only before revoke");
        revoke(&store, "r2", "alpha").expect("revoke");
        let elig = eligible_revisions(&store, &projects, "", "");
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
        let prod = eligible_revisions(&store, &projects, "", "production");
        assert!(prod.contains_key("r1"), "production must keep r1 — partial intermediate never governed it");
        let staging = eligible_revisions(&store, &projects, "", "staging");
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
        let elig = eligible_revisions(&store, &projects, "", "");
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
        let elig = eligible_revisions(&store, &projects, "", "");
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
        let elig = eligible_revisions(&store, &projects, "", "");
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
        let anc = chain_ancestors(&store);
        assert!(anc["chain-r3"].contains("chain-r2") && anc["chain-r3"].contains("chain-r1"), "transitive closure reaches the root");
        assert!(anc["chain-r2"].contains("chain-r1") && !anc["chain-r2"].contains("chain-r3"), "ancestry is directional");
        assert!(anc.get("chain-r1").is_none(), "the root itself has no ancestors");

        // Deleting the intermediate must not break lineage — tombstones carry it.
        delete_revision(&store, "chain-r2").expect("delete intermediate");
        let anc = chain_ancestors(&store);
        assert!(anc["chain-r3"].contains("chain-r1"), "tombstone linkage preserves transitive ancestry across deletion");
        assert!(anc["chain-r3"].contains("chain-r2"), "the purged intermediate remains visible to lineage");

        // Unchained revisions simply have no entry — callers default to empty.
        imp(&mut store, entry("solo-r1", "b", "alpha", None), "solo");
        let anc = chain_ancestors(&store);
        assert!(anc.get("solo-r1").is_none(), "unchained revisions have no lineage");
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
        let anc = chain_ancestors(&store);
        assert!(anc["branch-r2"].contains("branch-r1"), "r2 descends from r1");
        assert!(anc["branch-r3"].contains("branch-r1"), "r3 descends from r1");
        assert!(!anc["branch-r2"].contains("branch-r3"), "branches are NOT lineally related — r2 does not descend from r3");
        assert!(!anc["branch-r3"].contains("branch-r2"), "branches are NOT lineally related — r3 does not descend from r2");
    }
}
