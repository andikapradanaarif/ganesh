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
        let path = std::env::temp_dir().join(format!("mem-isotest-{}-{}.db", std::process::id(), uuid_simple()));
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

    #[test]
    fn chain_ancestors_for_matches_full_resolution_on_targets() {
        // F4 differential equivalence: targeted resolution must produce
        // exactly chain_ancestors' output restricted to the requested
        // revisions — across linear chains, tombstone-deleted intermediates,
        // branching corrections, self/mutual cycles and unchained revisions.
        let mut store = mem_store();
        // Linear chain lin1 <- lin2 <- lin3.
        imp(&mut store, entry("lin1", "a", "alpha", None), "v1");
        imp(&mut store, entry("lin2", "a", "alpha", Some("lin1")), "v2");
        imp(&mut store, entry("lin3", "a", "alpha", Some("lin2")), "v3");
        // Branching corrections of one shared ancestor.
        imp(&mut store, entry("br1", "b", "alpha", None), "w1");
        imp(&mut store, entry("br2", "b", "alpha", Some("br1")), "w2");
        imp(&mut store, entry("br3", "b", "alpha", Some("br1")), "w3");
        // Unchained revision.
        imp(&mut store, entry("solo", "c", "alpha", None), "solo text");
        // Self cycle and mutual cycle — never producible through import
        // validation, so construct the linkage directly: the walk's cycle
        // protection is exactly what is under test.
        store.conn.execute(
            "INSERT INTO sources (article_id, title, publisher, url, revision_url, license, retrieved, family)
             VALUES ('cycart', 'cycart', 't', '', '', 'CC0', '', '')",
            [],
        ).unwrap();
        for (rev, target) in [("selfcyc", "selfcyc"), ("muta", "mutb"), ("mutb", "muta")] {
            store.conn.execute(
                "INSERT INTO revisions (revision, article_id, digest, bytes, ingested_at, project, supersedes, supersede_mode)
                 VALUES (?1, 'cycart', 'd', 1, '2026-01-01', 'alpha', ?2, 'full')",
                params![rev, target],
            ).unwrap();
        }
        // Tombstone-bridged chain: tomb <- deleted intermediate.
        imp(&mut store, entry("tb1", "d", "alpha", None), "t1");
        imp(&mut store, entry("tb2", "d", "alpha", Some("tb1")), "t2");
        imp(&mut store, entry("tb3", "d", "alpha", Some("tb2")), "t3");
        delete_revision(&store, "tb2").expect("delete intermediate");

        let full = chain_ancestors(&store).expect("full ancestors");
        let targets = ["lin3", "lin2", "lin1", "br2", "br3", "br1", "solo", "selfcyc", "muta", "mutb", "tb3", "tb1", "nonexistent"];
        let targeted = chain_ancestors_for(&store, targets).expect("targeted ancestors");
        for t in targets {
            let expect = full.get(t).cloned().unwrap_or_default();
            let got = targeted.get(t).cloned().unwrap_or_default();
            assert_eq!(got, expect, "targeted resolution diverges for {t}");
        }
        // The targeted map carries entries for NOTHING outside the requested
        // revisions — that restriction is the entire point of the API.
        for k in targeted.keys() {
            assert!(targets.contains(&k.as_str()), "unexpected materialized entry for {k}");
        }
        // Cycle shapes terminate identically rather than looping.
        assert!(targeted["selfcyc"].contains("selfcyc"), "self cycle walk terminates with the self link collected, exactly as full resolution");
        assert!(targeted["muta"].contains("mutb") && targeted["muta"].contains("muta"), "mutual cycle matches full resolution");
    }

    #[test]
    fn chain_ancestors_for_scaling_search_stays_exact() {
        // F4 scaling repro: 1,000 unrelated linear-chain revision/tombstone
        // links plus one live searchable passage. Search must return the
        // exact right result while ancestry materialization covers only the
        // queried candidate revision — zero entries for the chain nodes.
        let mut store = mem_store();
        // Direct SQL construction: the chain nodes exist purely as linkage
        // noise, so import machinery per node is waste. Alternating live
        // revisions and tombstones mirrors purged-intermediate corpora.
        store.conn.execute(
            "INSERT INTO sources (article_id, title, publisher, url, revision_url, license, retrieved, family)
             VALUES ('noise', 'noise', 't', '', '', 'CC0', '', '')",
            [],
        ).unwrap();
        for i in 0..1000usize {
            let rev = format!("noise-{i}");
            let parent = if i == 0 { String::new() } else { format!("noise-{}", i - 1) };
            if i % 2 == 0 {
                store.conn.execute(
                    "INSERT INTO revisions (revision, article_id, digest, bytes, ingested_at, project, supersedes, supersede_mode)
                     VALUES (?1, 'noise', 'd', 1, '2026-01-01', 'alpha', ?2, 'full')",
                    params![rev, if parent.is_empty() { None } else { Some(parent) }],
                ).unwrap();
            } else {
                store.conn.execute(
                    "INSERT INTO revision_tombstones (revision, supersedes, supersede_mode, scope, project, digest, bytes, deleted_at)
                     VALUES (?1, ?2, 'full', '', 'alpha', 'd', 1, '2026-01-02')",
                    params![rev, parent],
                ).unwrap();
            }
        }
        // The live searchable passage.
        imp(&mut store, entry("live-r1", "live-article", "public", None), "Zebra stripes confuse predators at dusk.");
        store.rebuild_index().expect("rebuild");
        let cfg = crate::search::RetrievalConfig::default();
        let out = crate::search::search(&store, "zebra stripes predators", "alpha", &cfg).expect("search");
        assert_eq!(out.status, "ok", "search must resolve the live passage: {}", out.status);
        assert!(out.passages.iter().any(|p| p.text.contains("Zebra stripes confuse predators")), "exact passage returned: {:?}", out.passages.iter().map(|p| &p.text).collect::<Vec<_>>());
        let candidate_rev = out.passages[0].revision.clone();
        let targeted = chain_ancestors_for(&store, [candidate_rev.as_str()]).expect("targeted ancestors");
        for i in 0..1000usize {
            assert!(!targeted.contains_key(&format!("noise-{i}")), "no ancestry materialized for unrelated chain node noise-{i}");
        }
    }

    #[test]
    fn fts_hydration_plan_uses_indexed_rowid_not_vtable_scan() {
        let mut store = mem_store();
        imp(&mut store, entry("eqp-r1", "eqp-article", "public", None), "explain plan hydration evidence text");
        store.rebuild_index().expect("rebuild");
        // The exact production candidate-hydration join shape (F5 + G1
        // identity verification): passage -> mapping table -> FTS docid, with
        // the `f.passage_id = p.id` guard that makes a stale map row miss
        // rather than misjoin. FTS5 renders xBestIndex constraint
        // uptake in the VIRTUAL TABLE INDEX suffix: a bare `INDEX 0:` is the
        // full virtual-table scan (the old UNINDEXED passage_id join); the
        // `=` in `INDEX 0:=` is the rowid equality constraint pushed down for
        // a docid point lookup.
        let sql = "EXPLAIN QUERY PLAN SELECT f.index_text, p.revision, p.section, p.text, r.article_id, s.title,
                   COALESCE(r.occurred_at,''), r.source_type, r.author,
                   COALESCE(r.scope,''), COALESCE(r.effective_from,''), COALESCE(r.effective_until,'')
                   FROM passages p
                   JOIN revisions r ON p.revision = r.revision
                   JOIN sources s ON r.article_id = s.article_id
                   JOIN passage_fts_map m ON m.passage_id = p.id
                   JOIN passages_fts f ON f.rowid = m.fts_rowid
                   WHERE p.id = 'eqp-r1#p1' AND f.passage_id = p.id";
        let mut stmt = store.conn.prepare(sql).expect("prepare eqp");
        let rows = stmt.query_map([], |r| r.get::<_, String>(3)).expect("eqp rows");
        let plan = rows.flatten().collect::<Vec<_>>().join("\n");
        assert!(
            plan.contains("SEARCH m USING INDEX sqlite_autoindex_passage_fts_map_1 (passage_id=?)"),
            "mapping table must be an indexed point lookup, plan:\n{plan}"
        );
        let f_line = plan.lines().find(|l| l.contains("passages_fts") || l.contains(" f ")).unwrap_or("");
        let f_line = plan.lines().find(|l| l.trim_start().starts_with("SCAN f")).unwrap_or(f_line);
        assert!(
            f_line.contains("VIRTUAL TABLE INDEX 0:="),
            "FTS join must push the rowid equality down as a docid point lookup (`INDEX 0:=`), not the constraint-free full scan (`INDEX 0:`); line: {f_line:?} plan:\n{plan}"
        );
    }

    #[test]
    fn fts_map_survives_deletion_and_vacuum_into() {
        let path = std::env::temp_dir().join(format!("mem-vacuum-{}-{}.db", std::process::id(), uuid_simple()));
        let _ = std::fs::remove_file(&path);
        let mut store = Store::open(&path).expect("open");
        imp(&mut store, entry("vac-r1", "vac-article-a", "public", None), "Zebra stripes confuse predators at dusk.");
        imp(&mut store, entry("vac-r2", "vac-article-b", "public", None), "Quantum entropy vacuum deletion probe text.");
        store.rebuild_index().expect("rebuild");
        // Deleting the earlier revision punches rowid gaps into `passages` —
        // exactly the shape VACUUM INTO renumbers.
        let deleted = crate::store::delete_revision(&store, "vac-r1").expect("delete");
        assert!(deleted > 0, "rows deleted");
        let snap = std::env::temp_dir().join(format!("mem-vacuum-snap-{}-{}.db", std::process::id(), uuid_simple()));
        let _ = std::fs::remove_file(&snap);
        Store::snapshot_database(&path, &snap).expect("snapshot");
        drop(store);
        let restored = Store::open(&snap).expect("open restored");
        // The mapping must be internally consistent in the restored copy:
        // every mapped rowid must resolve to an FTS row carrying the same
        // passage_id — zero drift after VACUUM INTO renumbering.
        let drift: i64 = restored.conn.query_row(
            "SELECT COUNT(*) FROM passage_fts_map m LEFT JOIN passages_fts f ON f.rowid = m.fts_rowid WHERE f.passage_id IS NULL OR f.passage_id != m.passage_id",
            [], |r| r.get(0),
        ).expect("drift count");
        assert_eq!(drift, 0, "no passage_fts_map drift may survive VACUUM INTO");
        // Search still resolves the surviving passage with exact text.
        let cfg = crate::search::RetrievalConfig::default();
        let out = crate::search::search(&restored, "quantum entropy vacuum", "alpha", &cfg).expect("search");
        assert_eq!(out.status, "ok", "restored search resolves: {}", out.status);
        assert!(out.passages.iter().any(|p| p.text.contains("Quantum entropy vacuum deletion probe text")), "exact surviving text: {:?}", out.passages.iter().map(|p| &p.text).collect::<Vec<_>>());
        // And citations open through the restored database.
        let token = crate::citation::token_for("vac-r2#p1");
        let projects = vec!["public".to_string()];
        let opened = restored.open_citation_for_projects(&token, &projects).expect("open citation").expect("citation resolves");
        assert!(opened.text.contains("Quantum entropy vacuum deletion probe text"), "citation text exact: {}", opened.text);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&snap);
    }

    #[test]
    fn passage_fts_map_backfills_on_open_for_preexisting_dbs() {
        let path = std::env::temp_dir().join(format!("mem-backfill-{}-{}.db", std::process::id(), uuid_simple()));
        let _ = std::fs::remove_file(&path);
        let fts_count;
        {
            let mut store = Store::open(&path).expect("open");
            imp(&mut store, entry("bf-r1", "bf-article", "public", None), "Zebra stripes confuse predators at dusk.");
            store.rebuild_index().expect("rebuild");
            fts_count = store.conn.query_row("SELECT COUNT(*) FROM passages_fts", [], |r| r.get::<_, i64>(0)).expect("fts count");
            assert!(fts_count > 0, "fixture populated");
            // Simulate a pre-F5 v1 database: the mapping table exists (schema
            // is additive) but has never been populated.
            store.conn.execute("DELETE FROM passage_fts_map", []).expect("clear map");
        }
        // Reopening must repopulate the mapping once, atomically.
        let store = Store::open(&path).expect("reopen backfills");
        let map_count = store.conn.query_row("SELECT COUNT(*) FROM passage_fts_map", [], |r| r.get::<_, i64>(0)).expect("map count");
        assert_eq!(map_count, fts_count, "backfill repopulates one mapping row per FTS row");
        let drift: i64 = store.conn.query_row(
            "SELECT COUNT(*) FROM passage_fts_map m LEFT JOIN passages_fts f ON f.rowid = m.fts_rowid WHERE f.passage_id IS NULL OR f.passage_id != m.passage_id",
            [], |r| r.get(0),
        ).expect("drift");
        assert_eq!(drift, 0, "backfilled mapping is exact");
        let cfg = crate::search::RetrievalConfig::default();
        let out = crate::search::search(&store, "zebra stripes predators", "alpha", &cfg).expect("search");
        assert_eq!(out.status, "ok", "search succeeds through indexed hydration: {}", out.status);
        let _ = std::fs::remove_file(&path);
    }

    /// Reference citation decision replicating the pre-F9 whole-store
    /// implementation exactly: bulk metadata scan + full eligibility
    /// analysis. The differential parity test pins the targeted
    /// implementation against this reference on every edge case.
    fn reference_citation_decision(store: &Store, revision: &str, projects: &[String]) -> Option<bool> {
        let metas = crate::store::all_revision_meta(store).expect("metas");
        let meta = metas.iter().find(|m| m.revision == revision)?.clone();
        if !crate::store::visible_to(store, &meta, projects).expect("visible") {
            return None;
        }
        let analysis = crate::store::eligibility_analysis(store, projects, None, "").expect("analysis");
        let links: Vec<String> = {
            let mut stmt = store.conn.prepare("SELECT support_revision FROM supports WHERE claim_revision = ?1").expect("prep");
            stmt.query_map(rusqlite::params![revision], |row| row.get::<_, String>(0))
                .expect("query").flatten().collect()
        };
        let tier2_backed = analysis.tier2_home_supported.contains(revision)
            && crate::store::is_tier2(store, revision).expect("tier2");
        let support_valid = links.is_empty()
            || links.iter().any(|sup| analysis.grounded.contains(sup))
            || tier2_backed;
        if !support_valid {
            return None;
        }
        if analysis.eligible.contains_key(revision) {
            Some(false)
        } else if analysis.superseded.contains(revision) {
            Some(true)
        } else {
            None
        }
    }

    fn actual_citation_decision(store: &Store, revision: &str, projects: &[String]) -> Option<bool> {
        let token = crate::citation::token_for(&format!("{revision}#p1"));
        store.open_citation_for_projects(&token, projects).expect("open").map(|o| o.superseded)
    }

    #[test]
    fn targeted_citation_open_matches_full_analysis_on_every_edge_case() {
        let mut store = mem_store();
        // 1. Plain visible citation.
        imp(&mut store, entry("f9-plain", "a1", "alpha", None), "plain visible evidence");
        // 2. Private citation invisible to the alpha caller.
        imp(&mut store, entry("f9-private", "a2", "beta", None), "beta private evidence");
        // 3. Revoked revision.
        imp(&mut store, entry("f9-revoked", "a3", "alpha", None), "revoked evidence");
        revoke(&store, "f9-revoked", "alpha").expect("revoke");
        // 4. Directly superseded revision.
        imp(&mut store, entry("f9-sup1", "a4", "alpha", None), "original claim");
        imp(&mut store, entry("f9-sup1c", "a4", "alpha", Some("f9-sup1")), "corrected claim");
        // 5. Three-hop superseded chain.
        imp(&mut store, entry("f9-ch1", "a5", "alpha", None), "chain v1");
        imp(&mut store, entry("f9-ch2", "a5", "alpha", Some("f9-ch1")), "chain v2");
        imp(&mut store, entry("f9-ch3", "a5", "alpha", Some("f9-ch2")), "chain v3");
        imp(&mut store, entry("f9-ch4", "a5", "alpha", Some("f9-ch3")), "chain v4");
        // 6. Tombstone-bridged superseded chain: intermediate purged after the
        //    head correction lands.
        imp(&mut store, entry("f9-tb1", "a6", "alpha", None), "tomb chain v1");
        imp(&mut store, entry("f9-tb2", "a6", "alpha", Some("f9-tb1")), "tomb chain v2");
        imp(&mut store, entry("f9-tb3", "a6", "alpha", Some("f9-tb2")), "tomb chain v3");
        delete_revision(&store, "f9-tb2").expect("purge intermediate");
        // 7. Partial scoped supersession must NOT mark the unscoped citation.
        imp(&mut store, entry("f9-ps1", "a7", "alpha", None), "broad original");
        let mut e_ps2 = entry("f9-ps2", "a7", "alpha", Some("f9-ps1"));
        e_ps2.supersede_mode = "partial".into();
        e_ps2.scope = "staging".into();
        imp(&mut store, e_ps2, "staging-only correction");
        // 8. Revoked superseder must NOT mark the predecessor superseded.
        imp(&mut store, entry("f9-rs1", "a8", "alpha", None), "predecessor content");
        imp(&mut store, entry("f9-rs2", "a8", "alpha", Some("f9-rs1")), "malicious correction");
        revoke(&store, "f9-rs2", "alpha").expect("revoke superseder");
        // 9. Valid supported claim.
        imp(&mut store, entry("f9-ev1", "a9", "alpha", None), "independent evidence");
        let mut e_cl1 = entry("f9-cl1", "a9b", "alpha", None);
        e_cl1.supports = vec!["f9-ev1".to_string()];
        imp(&mut store, e_cl1, "supported claim");
        // 10. Revoked-support claim must withhold.
        imp(&mut store, entry("f9-ev2", "a10", "alpha", None), "soon revoked evidence");
        let mut e_cl2 = entry("f9-cl2", "a10b", "alpha", None);
        e_cl2.supports = vec!["f9-ev2".to_string()];
        imp(&mut store, e_cl2, "claim on revoked support");
        revoke(&store, "f9-ev2", "alpha").expect("revoke support");
        // 11. Superseded-support claim must withhold (link points at the
        //     superseded original, not the correction).
        imp(&mut store, entry("f9-ev3", "a11", "alpha", None), "outdated evidence");
        imp(&mut store, entry("f9-ev3c", "a11", "alpha", Some("f9-ev3")), "corrected evidence");
        let mut e_cl3 = entry("f9-cl3", "a11b", "alpha", None);
        e_cl3.supports = vec!["f9-ev3".to_string()];
        imp(&mut store, e_cl3, "claim on superseded support");
        // 12. Mutual support cycle must withhold both ways.
        let mut e_cya = entry("f9-cya", "a12", "alpha", None);
        e_cya.supports = vec!["f9-cyb".to_string()];
        imp(&mut store, e_cya, "cyclic claim a");
        let mut e_cyb = entry("f9-cyb", "a12b", "alpha", None);
        e_cyb.supports = vec!["f9-cya".to_string()];
        imp(&mut store, e_cyb, "cyclic claim b");
        // 13. Tier-2 home-grounded cross-project publication: private alpha
        //     evidence backs a publication shared with beta.
        imp(&mut store, entry("f9-tev", "a13", "alpha", None), "private backing evidence");
        let mut e_tpub = entry("f9-tpub", "a13b", "alpha", None);
        e_tpub.supports = vec!["f9-tev".to_string()];
        e_tpub.audience = "beta".into();
        imp(&mut store, e_tpub, "tier2 cross-project publication");
        store.conn.execute(
            "INSERT INTO tier2_meta (revision, record_kind, category, use_when, check_locally, verification_status, payload_json) VALUES ('f9-tpub', 'lesson', 'c', '', '', 'proposed', '{}')",
            [],
        ).expect("tier2 meta");
        // 14. Non-tier-2 private-support cross-project claim — the
        //     confused-deputy shape — must withhold for the recipient.
        let mut e_npub = entry("f9-npub", "a14", "alpha", None);
        e_npub.supports = vec!["f9-tev".to_string()];
        e_npub.audience = "beta".into();
        imp(&mut store, e_npub, "non-tier2 cross-project claim");

        let alpha = vec!["alpha".to_string()];
        let beta = vec!["beta".to_string()];
        let cases: Vec<(&str, &[String], Option<bool>)> = vec![
            ("f9-plain", &alpha, Some(false)),
            ("f9-private", &alpha, None),
            ("f9-revoked", &alpha, None),
            ("f9-sup1", &alpha, Some(true)),
            ("f9-ch1", &alpha, Some(true)),
            ("f9-ch2", &alpha, Some(true)),
            ("f9-ch3", &alpha, Some(true)),
            ("f9-ch4", &alpha, Some(false)),
            ("f9-tb1", &alpha, Some(true)),
            ("f9-tb3", &alpha, Some(false)),
            ("f9-ps1", &alpha, Some(false)),
            ("f9-rs1", &alpha, Some(false)),
            ("f9-cl1", &alpha, Some(false)),
            ("f9-ev1", &alpha, Some(false)),
            ("f9-cl2", &alpha, None),
            ("f9-cl3", &alpha, None),
            ("f9-cya", &alpha, None),
            ("f9-cyb", &alpha, None),
            ("f9-tpub", &beta, Some(false)),
            ("f9-npub", &beta, None),
        ];
        for (revision, projects, expected) in &cases {
            let reference = reference_citation_decision(&store, revision, projects);
            let actual = actual_citation_decision(&store, revision, projects);
            assert_eq!(
                actual, reference,
                "targeted citation decision must match the whole-store reference for {revision}: targeted {actual:?} vs reference {reference:?}"
            );
            assert_eq!(
                actual, *expected,
                "spec-expected decision for {revision}: got {actual:?}, want {expected:?} (reference {reference:?})"
            );
        }
    }

    #[test]
    fn citation_open_never_scans_whole_store_metadata() {
        let mut store = mem_store();
        // 2,000 unrelated revisions plus one cited revision: the targeted
        // open must resolve without a single whole-store metadata scan.
        store.conn.execute(
            "INSERT INTO sources (article_id, title, publisher, url, revision_url, license, retrieved, family) VALUES ('noise', 'n', 'n', '', '', '', '', '')",
            [],
        ).expect("noise source");
        for i in 0..2000usize {
            store.conn.execute(
                "INSERT INTO revisions (revision, article_id, digest, bytes, ingested_at, project, supersedes, supersede_mode)
                 VALUES (?1, 'noise', 'd', 1, '2026-01-01', 'alpha', ?2, 'full')",
                rusqlite::params![format!("f9noise-{i}"), if i == 0 { None } else { Some(format!("f9noise-{}", i - 1)) }],
            ).expect("noise insert");
        }
        imp(&mut store, entry("f9-cited", "cited-article", "alpha", None), "cited evidence text");
        store.all_revision_meta_calls.set(0);
        let decision = actual_citation_decision(&store, "f9-cited", &["alpha".to_string()]);
        assert_eq!(decision, Some(false), "plain cited revision opens unmarked");
        let scans = store.all_revision_meta_calls.get();
        assert_eq!(scans, 0, "citation open must not perform a single whole-store metadata scan, got {scans}");
    }

    // ---- G1/G2: passage_fts_map integrity, identity-verified deletion ----

    fn fts_pairs(store: &Store) -> Vec<(String, i64)> {
        let mut stmt = store.conn.prepare("SELECT passage_id, rowid FROM passages_fts ORDER BY passage_id").unwrap();
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
    }
    fn map_pairs(store: &Store) -> Vec<(String, i64)> {
        let mut stmt = store.conn.prepare("SELECT passage_id, fts_rowid FROM passage_fts_map ORDER BY passage_id").unwrap();
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
    }

    #[test]
    fn g1_partial_map_repairs_on_open_after_mixed_version_write() {
        // Repro A: an older binary (pre-mapping) writes C into passages +
        // passages_fts without touching passage_fts_map. Reopening must
        // detect the partial map and repair it exactly.
        let path = std::env::temp_dir().join(format!("mem-g1a-{}-{}.db", std::process::id(), uuid_simple()));
        let _ = std::fs::remove_file(&path);
        {
            let mut store = Store::open(&path).expect("open");
            imp(&mut store, entry("g1a-ra", "g1a-art", "public", None), "alpha beacon passage text");
            imp(&mut store, entry("g1a-rb", "g1a-art2", "public", None), "bravo beacon passage text");
            store.rebuild_index().expect("rebuild");
            // Simulate the older binary: raw C insertion bypassing the map.
            imp(&mut store, entry("g1a-rc", "g1a-art3", "public", None), "charlie beacon passage text");
            store.conn.execute("DELETE FROM passage_fts_map WHERE passage_id LIKE 'g1a-rc%'", []).expect("strip C map rows");
            let stripped: i64 = store.conn.query_row("SELECT COUNT(*) FROM passage_fts_map WHERE passage_id LIKE 'g1a-rc%'", [], |r| r.get(0)).unwrap();
            assert_eq!(stripped, 0, "C unmapped before reopen");
        }
        let store = Store::open(&path).expect("reopen repairs");
        assert_eq!(fts_pairs(&store), map_pairs(&store), "exact bijection after repair");
        assert!(map_pairs(&store).iter().any(|(pid, _)| pid.starts_with("g1a-rc")), "C mapped after repair");
        let cfg = crate::search::RetrievalConfig::default();
        let out = crate::search::search(&store, "charlie beacon", "alpha", &cfg).expect("search");
        assert_eq!(out.status, "ok", "C searchable after repair: {}", out.status);
        assert!(out.passages.iter().any(|p| p.text.contains("charlie beacon passage text")));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn g1_permuted_docids_repair_on_open_and_delete_stays_exact() {
        // Repro B: an older binary rebuilds passages_fts wholesale in
        // reversed order — docids permute while the stale map keeps the old
        // numbering. Reopen must detect the permutation (counts match but
        // rows diverge) and repair; deletion must then remove exactly the
        // right rows.
        let path = std::env::temp_dir().join(format!("mem-g1b-{}-{}.db", std::process::id(), uuid_simple()));
        let _ = std::fs::remove_file(&path);
        {
            let mut store = Store::open(&path).expect("open");
            imp(&mut store, entry("g1b-ra", "g1b-art", "public", None), "alpha beacon passage text");
            imp(&mut store, entry("g1b-rb", "g1b-art2", "public", None), "bravo beacon passage text");
            imp(&mut store, entry("g1b-rc", "g1b-art3", "public", None), "charlie beacon passage text");
            store.rebuild_index().expect("rebuild");
            // Simulate the mixed-version rebuild: FTS rewritten in reversed
            // order, map left stale with the pre-rebuild numbering.
            let rows: Vec<(String, String)> = {
                let mut stmt = store.conn.prepare("SELECT passage_id, index_text FROM passages_fts ORDER BY rowid").unwrap();
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
            };
            store.conn.execute_batch("DELETE FROM passages_fts;").unwrap();
            for (pid, text) in rows.iter().rev() {
                store.conn.execute("INSERT INTO passages_fts (passage_id, index_text) VALUES (?1, ?2)", params![pid, text]).unwrap();
            }
            assert_ne!(fts_pairs(&store), map_pairs(&store), "docids permuted before reopen");
        }
        let store = Store::open(&path).expect("reopen repairs permutation");
        assert_eq!(fts_pairs(&store), map_pairs(&store), "bijection restored after permuted rebuild");
        // Delete B: exactly B's rows leave the FTS table; C survives intact.
        crate::store::delete_revision(&store, "g1b-rb").expect("delete B");
        let remaining = fts_pairs(&store);
        assert!(!remaining.iter().any(|(pid, _)| pid.starts_with("g1b-rb")), "B purged from FTS");
        assert!(remaining.iter().any(|(pid, _)| pid.starts_with("g1b-rc")), "C survives in FTS");
        let cfg = crate::search::RetrievalConfig::default();
        let out = crate::search::search(&store, "charlie beacon", "alpha", &cfg).expect("search");
        assert_eq!(out.status, "ok");
        assert!(out.passages.iter().any(|p| p.text.contains("charlie beacon passage text")), "C still searchable");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn g2_in_session_stale_map_never_deletes_wrong_passage() {
        // In-session staleness: the map is corrupted AFTER open (no reopen
        // repair can intervene). The identity-verified delete must never
        // remove the unrelated passage the stale rowid points at.
        let mut store = mem_store();
        imp(&mut store, entry("g2-ra", "g2-art", "public", None), "alpha beacon passage text");
        imp(&mut store, entry("g2-rb", "g2-art2", "public", None), "bravo beacon passage text");
        imp(&mut store, entry("g2-rc", "g2-art3", "public", None), "charlie beacon passage text");
        store.rebuild_index().expect("rebuild");
        // Swap B's and C's mapping rowids directly — in-session corruption
        // (a true swap, so the unique docid index stays satisfied; the map
        // is simply wrong about which docid belongs to which passage).
        let rowid_of = |st: &Store, like: &str| -> i64 {
            st.conn.query_row("SELECT fts_rowid FROM passage_fts_map WHERE passage_id LIKE ?1", params![like], |r| r.get(0)).expect("rowid")
        };
        let b_rowid = rowid_of(&store, "g2-rb%");
        let c_rowid = rowid_of(&store, "g2-rc%");
        store.conn.execute("UPDATE passage_fts_map SET fts_rowid = -1 WHERE passage_id LIKE 'g2-rb%'", []).unwrap();
        store.conn.execute("UPDATE passage_fts_map SET fts_rowid = ?1 WHERE passage_id LIKE 'g2-rc%'", params![b_rowid]).unwrap();
        store.conn.execute("UPDATE passage_fts_map SET fts_rowid = ?1 WHERE passage_id LIKE 'g2-rb%'", params![c_rowid]).unwrap();
        crate::store::delete_revision(&store, "g2-rb").expect("delete B");
        let fts = fts_pairs(&store);
        assert!(!fts.iter().any(|(pid, _)| pid.starts_with("g2-rb")), "B fully absent from FTS");
        assert!(fts.iter().any(|(pid, _)| pid.starts_with("g2-rc")), "C survives — the stale rowid never deleted C's text");
        assert!(map_pairs(&store).iter().all(|(pid, _)| !pid.starts_with("g2-rb")), "B absent from map");
        let cfg = crate::search::RetrievalConfig::default();
        let out = crate::search::search(&store, "charlie beacon", "alpha", &cfg).expect("search");
        assert_eq!(out.status, "ok");
        assert!(out.passages.iter().any(|p| p.text.contains("charlie beacon passage text")), "C still searchable");
    }

    #[test]
    fn g2_delete_error_rolls_back_entire_transaction() {
        let mut store = mem_store();
        imp(&mut store, entry("g2e-r1", "g2e-art", "public", None), "rollback beacon passage text");
        store.rebuild_index().expect("rebuild");
        let count = |st: &Store, sql: &str| st.conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        let before = (
            count(&store, "SELECT COUNT(*) FROM revisions"),
            count(&store, "SELECT COUNT(*) FROM passages"),
            count(&store, "SELECT COUNT(*) FROM citations"),
            count(&store, "SELECT COUNT(*) FROM passages_fts"),
            count(&store, "SELECT COUNT(*) FROM passage_fts_map"),
        );
        store.conn.execute_batch(
            "CREATE TRIGGER injected_fts_map_fault BEFORE DELETE ON passage_fts_map
             BEGIN SELECT RAISE(ABORT, 'injected fts map fault'); END;",
        ).expect("install fault trigger");
        let err = crate::store::delete_revision(&store, "g2e-r1").expect_err("delete must fail closed");
        let msg = format!("{err:?}");
        assert!(msg.contains("injected fts map fault"), "fault surfaces, got: {msg}");
        let after = (
            count(&store, "SELECT COUNT(*) FROM revisions"),
            count(&store, "SELECT COUNT(*) FROM passages"),
            count(&store, "SELECT COUNT(*) FROM citations"),
            count(&store, "SELECT COUNT(*) FROM passages_fts"),
            count(&store, "SELECT COUNT(*) FROM passage_fts_map"),
        );
        assert_eq!(before, after, "every table survives unchanged — full rollback");
        store.conn.execute_batch("DROP TRIGGER injected_fts_map_fault").unwrap();
    }

    #[test]
    fn g2_fts_delete_plan_uses_docid_lookup() {
        let mut store = mem_store();
        imp(&mut store, entry("g2q-r1", "g2q-art", "public", None), "plan beacon text");
        store.rebuild_index().expect("rebuild");
        // The production two-step delete shape: rowid + identity guard.
        let mut stmt = store.conn.prepare(
            "EXPLAIN QUERY PLAN DELETE FROM passages_fts WHERE rowid = 1 AND passage_id = 'x'"
        ).expect("prepare");
        let rows = stmt.query_map([], |r| r.get::<_, String>(3)).expect("rows");
        let plan = rows.flatten().collect::<Vec<_>>().join("\n");
        assert!(
            plan.contains("VIRTUAL TABLE INDEX 0:="),
            "delete must push the rowid equality down as a docid point lookup, plan:\n{plan}"
        );
    }

    // ---- G5/G6/G9: linear eligibility, bounded targeted support, cache key ----

    fn insert_plain_revisions(store: &Store, prefix: &str, n: usize) -> Vec<String> {
        store.conn.execute(
            "INSERT OR IGNORE INTO sources (article_id, title, publisher, url, revision_url, license, retrieved, family) VALUES ('g5src', 'n', 'n', '', '', '', '', '')",
            [],
        ).expect("source");
        let mut ids = Vec::new();
        for i in 0..n {
            let rev = format!("{prefix}-{i}");
            store.conn.execute(
                "INSERT INTO revisions (revision, article_id, digest, bytes, ingested_at, project, supersedes, supersede_mode)
                 VALUES (?1, 'g5src', 'd', 1, '2026-01-01', 'alpha', NULL, 'full')",
                rusqlite::params![rev],
            ).expect("revision");
            ids.push(rev);
        }
        ids
    }

    fn link_supports(store: &Store, claim: &str, support: &str) {
        store.conn.execute(
            "INSERT INTO supports (claim_revision, support_revision) VALUES (?1, ?2)",
            rusqlite::params![claim, support],
        ).expect("support link");
    }

    #[test]
    fn g5_large_support_closures_fall_back_to_bulk_with_exact_decisions() {
        let mut store = mem_store();
        // 1,000 direct supports on one citation target.
        imp(&mut store, entry("g5-direct", "g5-art1", "alpha", None), "direct fanout claim text");
        let fan = insert_plain_revisions(&store, "g5fan", 1000);
        for s in &fan {
            link_supports(&store, "g5-direct", s);
        }
        // 1,000-hop transitive support chain on a second target.
        imp(&mut store, entry("g5-chain", "g5-art2", "alpha", None), "transitive chain claim text");
        let chain = insert_plain_revisions(&store, "g5chain", 1000);
        link_supports(&store, "g5-chain", &chain[0]);
        for i in 0..999 {
            link_supports(&store, &chain[i], &chain[i + 1]);
        }

        let alpha = vec!["alpha".to_string()];
        // Valid large closures: correct decision AND the bulk fallback fired.
        store.all_revision_meta_calls.set(0);
        let d = actual_citation_decision(&store, "g5-direct", &alpha);
        assert_eq!(d, Some(false), "1,000 valid direct supports ground the claim");
        assert!(store.all_revision_meta_calls.get() > 0, "1,000 direct supports must trip the bulk fallback");
        store.all_revision_meta_calls.set(0);
        let c = actual_citation_decision(&store, "g5-chain", &alpha);
        assert_eq!(c, Some(false), "1,000-hop valid transitive chain grounds the claim");
        assert!(store.all_revision_meta_calls.get() > 0, "1,000-hop transitive chain must trip the bulk fallback");
        // Reference parity is structural for the bulk path (it IS the
        // reference algorithm), but the decisions must still match the
        // spec-expected outcomes above — verified directly.

        // Revoked root failure: the transitive chain's root evidence is
        // revoked, cascading grounding failure all the way up.
        revoke(&store, &chain[999], "alpha").expect("revoke chain root");
        let c2 = actual_citation_decision(&store, "g5-chain", &alpha);
        assert_eq!(c2, None, "revoked chain root must cascade-grounding-fail the claim");
        let reference = reference_citation_decision(&store, "g5-chain", &alpha);
        assert_eq!(c2, reference, "bulk fallback decision matches the reference exactly");

        // Small closures stay strictly targeted: zero whole-store scans.
        imp(&mut store, entry("g5-zero", "g5-art3", "alpha", None), "unsupported plain claim");
        imp(&mut store, entry("g5-ev1", "g5-art4", "alpha", None), "single evidence");
        let mut e1 = entry("g5-one", "g5-art5", "alpha", None);
        e1.supports = vec!["g5-ev1".to_string()];
        imp(&mut store, e1, "single-support claim");
        let mut e10 = entry("g5-ten", "g5-art6", "alpha", None);
        let ten = insert_plain_revisions(&store, "g5ten", 10);
        e10.supports = ten.clone();
        imp(&mut store, e10, "ten-support claim");
        for (rev, want) in [("g5-zero", Some(false)), ("g5-one", Some(false)), ("g5-ten", Some(false))] {
            store.all_revision_meta_calls.set(0);
            let d = actual_citation_decision(&store, rev, &alpha);
            assert_eq!(d, want, "small closure decision for {rev}");
            assert_eq!(store.all_revision_meta_calls.get(), 0, "small closure for {rev} must stay targeted — zero whole-store scans");
        }
        // Cyclic small closure: never grounds, still zero scans.
        let mut eyc = entry("g5-cyca", "g5-art7", "alpha", None);
        eyc.supports = vec!["g5-cycb".to_string()];
        imp(&mut store, eyc, "cyclic a");
        let mut eyc2 = entry("g5-cycb", "g5-art8", "alpha", None);
        eyc2.supports = vec!["g5-cyca".to_string()];
        imp(&mut store, eyc2, "cyclic b");
        store.all_revision_meta_calls.set(0);
        assert_eq!(actual_citation_decision(&store, "g5-cyca", &alpha), None, "cyclic support never grounds");
        assert_eq!(store.all_revision_meta_calls.get(), 0, "cyclic small closure stays targeted");
        // Tier-2 home-grounded small closure: the reader view AND the home
        // view both evaluate strictly targeted — zero whole-store scans.
        imp(&mut store, entry("g5-tev", "g5-art9", "alpha", None), "private backing evidence");
        let mut e_t2 = entry("g5-t2pub", "g5-art10", "alpha", None);
        e_t2.supports = vec!["g5-tev".to_string()];
        e_t2.audience = "beta".into();
        imp(&mut store, e_t2, "tier2 small-closure publication");
        store.conn.execute(
            "INSERT INTO tier2_meta (revision, record_kind, category, use_when, check_locally, verification_status, payload_json) VALUES ('g5-t2pub', 'lesson', 'c', '', '', 'proposed', '{}')",
            [],
        ).expect("tier2 meta");
        let beta = vec!["beta".to_string()];
        store.all_revision_meta_calls.set(0);
        let t2 = actual_citation_decision(&store, "g5-t2pub", &beta);
        assert_eq!(t2, Some(false), "tier-2 home-grounded publication opens for the recipient");
        assert_eq!(store.all_revision_meta_calls.get(), 0, "tier-2 home-grounded small closure stays targeted across both view evaluations");
    }

    #[test]
    fn g9_delimiter_colliding_project_views_never_alias_cache_entries() {
        // The pre-fix view key joined sorted projects with \u{1f}: caller view
        // ["a","b"] and single-project view ["a\u{1f}b"] aliased onto ONE cache
        // entry. Inside one citation open the reader view is evaluated first
        // and the tier-2 home view second — so a collision makes the home
        // evaluation reuse the reader view's supersession decision.
        let mut store = mem_store();
        let home = "a\u{1f}b";
        // Private backing evidence in the delimiter-named home project.
        let mut e_ev = entry("g9-ev", "g9-art1", "alpha", None);
        e_ev.project = home.to_string();
        imp(&mut store, e_ev, "delimiter home evidence");
        // A corrector in project b supersedes the evidence: superseded in the
        // reader view ["a","b"], NOT superseded in the home view ["a\u{1f}b"].
        let mut e_corr = entry("g9-corr", "g9-art1", "alpha", Some("g9-ev"));
        e_corr.project = "b".to_string();
        imp(&mut store, e_corr, "correction visible only to b");
        // Tier-2 publication homed in the delimiter project, published to b.
        let mut e_pub = entry("g9-pub", "g9-art2", "alpha", None);
        e_pub.project = home.to_string();
        e_pub.supports = vec!["g9-ev".to_string()];
        e_pub.audience = "b".into();
        imp(&mut store, e_pub, "delimiter home publication");
        store.conn.execute(
            "INSERT INTO tier2_meta (revision, record_kind, category, use_when, check_locally, verification_status, payload_json) VALUES ('g9-pub', 'lesson', 'c', '', '', 'proposed', '{}')",
            [],
        ).expect("tier2 meta");

        let reader = vec!["a".to_string(), "b".to_string()];
        let decision = actual_citation_decision(&store, "g9-pub", &reader);
        let reference = reference_citation_decision(&store, "g9-pub", &reader);
        assert_eq!(decision, reference, "targeted decision matches the reference: {decision:?} vs {reference:?}");
        assert_eq!(
            decision,
            Some(false),
            "home-grounded publication must open: the evidence is superseded in the reader view but intact in the home view — a cache collision would wrongly withhold it"
        );
    }

    // ---- H2: single-query recursive supersession probe ----

    /// Raw chain-node insert with full control over linkage, scope and
    /// project — the differential fixtures need shapes the import path
    /// writes only indirectly.
    fn insert_rev_node(store: &Store, rev: &str, supersedes: Option<&str>, mode: &str, scope: &str, project: &str) {
        store.conn.execute(
            "INSERT OR IGNORE INTO sources (article_id, title, publisher, url, revision_url, license, retrieved, family) VALUES ('h2src', 'n', 'n', '', '', '', '', '')",
            [],
        ).expect("source");
        store.conn.execute(
            "INSERT INTO revisions (revision, article_id, digest, bytes, ingested_at, project, supersedes, supersede_mode, scope)
             VALUES (?1, 'h2src', 'd', 1, '2026-01-01', ?4, ?2, ?3, ?5)",
            rusqlite::params![rev, supersedes, mode, project, scope],
        ).expect("revision node");
    }

    /// A linear supersession descendant chain over `target`:
    /// `{prefix}0` supersedes target, `{prefix}{i}` supersedes `{prefix}{i-1}`.
    fn insert_chain(store: &Store, target: &str, prefix: &str, n: usize, project: &str) -> Vec<String> {
        let mut ids = Vec::new();
        let mut prev = target.to_string();
        for i in 0..n {
            let rev = format!("{prefix}{i}");
            insert_rev_node(store, &rev, Some(&prev), "full", "", project);
            prev = rev.clone();
            ids.push(rev);
        }
        ids
    }

    fn probe(store: &Store, target: &str, projects: &[String]) -> bool {
        crate::store::eligibility::is_superseded_unscoped_bounded(store, target, projects)
            .expect("probe").expect("grants within budget")
    }

    fn reference_superseded(store: &Store, target: &str, projects: &[String]) -> bool {
        crate::store::eligibility_analysis(store, projects, None, "")
            .expect("analysis").superseded.contains(target)
    }

    #[test]
    fn h2_probe_plan_is_indexed_coroutine_without_table_scans() {
        let mut store = mem_store();
        imp(&mut store, entry("h2q-r1", "h2q-art", "alpha", None), "plan fixture text");
        let sql = crate::store::eligibility::supersession_probe_sql(2);
        let mut stmt = store.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).expect("prepare eqp");
        let rows = stmt.query_map(rusqlite::params!["x", "alpha", "public"], |r| r.get::<_, String>(3)).expect("eqp rows");
        let plan = rows.flatten().collect::<Vec<_>>().join("\n");
        assert!(plan.contains("CO-ROUTINE rev_chain"), "recursive chain must run as a co-routine, plan:\n{plan}");
        assert!(plan.contains("idx_revisions_supersedes"), "live-edge arms must seek the supersedes index, plan:\n{plan}");
        assert!(plan.contains("idx_tombstones_supersedes"), "tombstone arms must seek the supersedes index, plan:\n{plan}");
        assert!(!plan.contains("SCAN revisions"), "no full scan of revisions, plan:\n{plan}");
        assert!(!plan.contains("SCAN revision_tombstones"), "no full scan of tombstones, plan:\n{plan}");
        assert!(!plan.contains("MATERIALIZE"), "the chain must stream, never materialize, plan:\n{plan}");
        // Stronger than the literal guard: the ONLY scan-like step anywhere
        // in the plan is iteration over the recursive chain output itself —
        // every table access is an index seek. In particular the outer
        // visibility join must probe revisions by primary key (CROSS JOIN
        // ordering), never drive from a full revisions scan.
        for line in plan.lines() {
            if line.contains("SCAN") {
                assert!(line.contains("SCAN c"), "only the chain co-routine may scan, offending line: {line}\nplan:\n{plan}");
            }
        }
    }

    #[test]
    fn h2_probe_matches_reference_on_every_shape_with_flat_sql_ops() {
        let store = mem_store();
        let alpha = vec!["alpha".to_string()];

        // ---- The three 1,000-descendant scaling cases ----
        // 1. Visible chain: probe short-circuits at the first visible
        //    descendant — but must still be ONE SQL operation.
        insert_rev_node(&store, "h2t-vis", None, "", "", "alpha");
        insert_chain(&store, "h2t-vis", "h2v", 1000, "alpha");
        // 2. Fully revoked chain: the probe expands every descendant inside
        //    SQLite's VM and still answers in ONE operation.
        insert_rev_node(&store, "h2t-rev", None, "", "", "alpha");
        let revchain = insert_chain(&store, "h2t-rev", "h2r", 1000, "alpha");
        for rev in &revchain {
            store.conn.execute(
                "INSERT INTO revocations (revision, project) VALUES (?1, 'alpha')",
                rusqlite::params![rev],
            ).expect("revoke");
        }
        // 3. Foreign-project chain: invisible to the alpha caller.
        insert_rev_node(&store, "h2t-for", None, "", "", "alpha");
        insert_chain(&store, "h2t-for", "h2f", 1000, "gamma");

        for (target, want, label) in [
            ("h2t-vis", true, "1,000 visible descendants"),
            ("h2t-rev", false, "1,000 revoked descendants"),
            ("h2t-for", false, "1,000 foreign-project descendants"),
        ] {
            store.citation_targeted_sql_ops.set(0);
            store.all_revision_meta_calls.set(0);
            let got = probe(&store, target, &alpha);
            assert_eq!(got, want, "{label}: probe decision");
            assert_eq!(got, reference_superseded(&store, target, &alpha), "{label}: bit-parity with eligibility_analysis");
            // The reference call above bumped the meta counter — re-measure
            // the probe in isolation for the flat-ops guarantee.
            store.citation_targeted_sql_ops.set(0);
            store.all_revision_meta_calls.set(0);
            let again = probe(&store, target, &alpha);
            assert_eq!(again, want);
            assert_eq!(store.citation_targeted_sql_ops.get(), 1, "{label}: exactly ONE SQL query");
            assert_eq!(store.all_revision_meta_calls.get(), 0, "{label}: zero whole-store metadata scans");
        }

        // ---- Tombstone-bridged chain: live visible head across purged
        // intermediates still retires the target; a chain ending in
        // tombstones alone does not. ----
        insert_rev_node(&store, "h2t-tomb", None, "", "", "alpha");
        store.conn.execute_batch(
            "INSERT INTO revision_tombstones (revision, supersedes, supersede_mode, scope, deleted_at) VALUES ('h2tm1', 'h2t-tomb', 'full', '', '2026-01-02');
             INSERT INTO revision_tombstones (revision, supersedes, supersede_mode, scope, deleted_at) VALUES ('h2tm2', 'h2tm1', 'full', '', '2026-01-02');",
        ).expect("tombstones");
        insert_rev_node(&store, "h2th", Some("h2tm2"), "full", "", "alpha");
        assert!(probe(&store, "h2t-tomb", &alpha), "tombstone-bridged visible head supersedes");
        assert_eq!(probe(&store, "h2t-tomb", &alpha), reference_superseded(&store, "h2t-tomb", &alpha));
        // Negative control: no live head anywhere — tombstones never count.
        insert_rev_node(&store, "h2t-dead", None, "", "", "alpha");
        store.conn.execute(
            "INSERT INTO revision_tombstones (revision, supersedes, supersede_mode, scope, deleted_at) VALUES ('h2tm3', 'h2t-dead', 'full', '', '2026-01-02')",
            [],
        ).expect("dead tombstone");
        assert!(!probe(&store, "h2t-dead", &alpha), "tombstone-only chain never supersedes");
        assert_eq!(probe(&store, "h2t-dead", &alpha), reference_superseded(&store, "h2t-dead", &alpha));

        // ---- Partial-scoped boundary: the partial link never propagates
        // into an unscoped read, even with a full correction above it. ----
        insert_rev_node(&store, "h2t-part", None, "", "", "alpha");
        insert_rev_node(&store, "h2p1", Some("h2t-part"), "partial", "staging", "alpha");
        insert_rev_node(&store, "h2p2", Some("h2p1"), "full", "", "alpha");
        assert!(!probe(&store, "h2t-part", &alpha), "partial boundary walls off the target");
        assert_eq!(probe(&store, "h2t-part", &alpha), reference_superseded(&store, "h2t-part", &alpha));
        assert!(probe(&store, "h2p1", &alpha), "the partial corrector itself IS superseded by the full one");
        assert_eq!(probe(&store, "h2p1", &alpha), reference_superseded(&store, "h2p1", &alpha));

        // ---- Cycles: self-loop and mutual pair both terminate and match. ----
        insert_rev_node(&store, "h2self", Some("h2self"), "full", "", "alpha");
        assert!(probe(&store, "h2self", &alpha), "visible self-loop supersedes itself");
        assert_eq!(probe(&store, "h2self", &alpha), reference_superseded(&store, "h2self", &alpha));
        insert_rev_node(&store, "h2cycA", Some("h2cycB"), "full", "", "alpha");
        insert_rev_node(&store, "h2cycB", Some("h2cycA"), "full", "", "alpha");
        for t in ["h2cycA", "h2cycB"] {
            assert!(probe(&store, t, &alpha), "mutual cycle member {t} superseded");
            assert_eq!(probe(&store, t, &alpha), reference_superseded(&store, t, &alpha));
        }

        // ---- Multi-grant partial revocation: revoked in its own project
        // but granted through an unrevoked audience project — still visible
        // to a caller holding the audience grant, invisible without it. ----
        insert_rev_node(&store, "h2t-mg", None, "", "", "alpha");
        insert_rev_node(&store, "h2mg1", Some("h2t-mg"), "full", "", "alpha");
        store.conn.execute(
            "INSERT INTO revision_audiences (revision, project) VALUES ('h2mg1', 'beta')",
            [],
        ).expect("audience grant");
        store.conn.execute(
            "INSERT INTO revocations (revision, project) VALUES ('h2mg1', 'alpha')",
            [],
        ).expect("own-project revocation");
        let alpha_beta = vec!["alpha".to_string(), "beta".to_string()];
        assert!(probe(&store, "h2t-mg", &alpha_beta), "unrevoked audience grant keeps the corrector visible");
        assert_eq!(probe(&store, "h2t-mg", &alpha_beta), reference_superseded(&store, "h2t-mg", &alpha_beta));
        assert!(!probe(&store, "h2t-mg", &alpha), "own-project revocation alone hides it");
        assert_eq!(probe(&store, "h2t-mg", &alpha), reference_superseded(&store, "h2t-mg", &alpha));

        // ---- Unbroken target control: nothing supersedes it. ----
        insert_rev_node(&store, "h2t-free", None, "", "", "alpha");
        assert!(!probe(&store, "h2t-free", &alpha));
        assert_eq!(probe(&store, "h2t-free", &alpha), reference_superseded(&store, "h2t-free", &alpha));
    }

    // ---- H3: adaptive budget, no cliff, bounded aborts ----

    #[test]
    fn h3_no_cliff_63_to_66_supports_all_stay_targeted() {
        let mut store = mem_store();
        // 1,200 independent background revisions: max_nodes = total/4 far
        // above the 64/65/66 closure sizes — the adaptive budget must keep
        // ALL of them on the batched targeted path where the fixed-64
        // budget cliffed at 65.
        insert_plain_revisions(&store, "h3bg", 1200);
        for n in [63usize, 64, 65, 66] {
            let sups = insert_plain_revisions(&store, &format!("h3s{n}"), n);
            let claim = format!("h3-c{n}");
            let mut e = entry(&claim, &format!("h3-art{n}"), "alpha", None);
            e.supports = sups;
            imp(&mut store, e, &format!("{n}-support claim text"));
        }
        let alpha = vec!["alpha".to_string()];
        for n in [63usize, 64, 65, 66] {
            let claim = format!("h3-c{n}");
            store.citation_targeted_sql_ops.set(0);
            store.all_revision_meta_calls.set(0);
            let d = actual_citation_decision(&store, &claim, &alpha);
            assert_eq!(d, Some(false), "{n} direct supports: valid grounded claim opens");
            assert_eq!(store.all_revision_meta_calls.get(), 0, "{n} direct supports must stay targeted — zero whole-store scans");
            let ops = store.citation_targeted_sql_ops.get();
            assert!(ops <= 10, "{n} direct supports: batched evaluation in <= 10 SQL ops, got {ops}");
            assert!(ops >= 3, "{n} direct supports: adaptive count + batches actually ran, got {ops}");
            assert_eq!(d, reference_citation_decision(&store, &claim, &alpha), "{n}: bit-parity with reference");
        }
    }

    #[test]
    fn h3_fanout_beyond_budget_aborts_mid_cursor_with_exact_fallback_parity() {
        let mut store = mem_store();
        // Small store: max_nodes is the 64 floor. One claim supported by a
        // node that is itself supported by 200 fan-out nodes — the closure
        // explodes past the budget inside the FIRST frontier batch, so the
        // cursor-streaming abort must fire mid-iteration.
        let fan = insert_plain_revisions(&store, "h3fan", 200);
        insert_rev_node(&store, "h3mid", None, "", "", "alpha");
        for f in &fan {
            link_supports(&store, "h3mid", f);
        }
        let mut e = entry("h3-wide", "h3-artw", "alpha", None);
        e.supports = vec!["h3mid".to_string()];
        imp(&mut store, e, "wide fanout claim text");
        let alpha = vec!["alpha".to_string()];
        store.citation_targeted_sql_ops.set(0);
        store.all_revision_meta_calls.set(0);
        let d = actual_citation_decision(&store, "h3-wide", &alpha);
        assert_eq!(d, Some(false), "valid wide-fanout support still grounds through the bulk fallback");
        assert!(store.all_revision_meta_calls.get() > 0, "fan-out beyond budget must fall back to the bulk analysis");
        assert_eq!(d, reference_citation_decision(&store, "h3-wide", &alpha), "fallback decision is bit-identical");
        // The abort is cheap: a handful of batched ops, never per-node SQL.
        let ops = store.citation_targeted_sql_ops.get();
        assert!(ops <= 10, "mid-cursor abort stays batched, got {ops} ops");
    }

    #[test]
    fn h3_reverse_cone_overflow_falls_back_without_misclassifying_superseded_support() {
        let mut store = mem_store();
        // Small store (64-node budget). The claim's only support is
        // superseded through a 100-deep visible chain: the reverse cone is
        // larger than the budget, so a truncated cone would hide the visible
        // head and misclassify the support as current. The budget guard must
        // fire instead and the bulk fallback must withhold the citation.
        insert_rev_node(&store, "h3sup", None, "", "", "alpha");
        insert_chain(&store, "h3sup", "h3d", 100, "alpha");
        let mut e = entry("h3-deep", "h3-artd", "alpha", None);
        e.supports = vec!["h3sup".to_string()];
        imp(&mut store, e, "deeply superseded support claim");
        let alpha = vec!["alpha".to_string()];
        store.citation_targeted_sql_ops.set(0);
        store.all_revision_meta_calls.set(0);
        let d = actual_citation_decision(&store, "h3-deep", &alpha);
        assert_eq!(d, None, "superseded support must NEVER ground the claim — no misclassification");
        assert!(store.all_revision_meta_calls.get() > 0, "cone overflow must fall back to the bulk analysis");
        assert_eq!(d, reference_citation_decision(&store, "h3-deep", &alpha), "fallback matches the reference exactly");
        // Control: without the chain the same claim opens strictly targeted,
        // proving the fixture itself is otherwise valid.
        insert_rev_node(&store, "h3sup2", None, "", "", "alpha");
        let mut e2 = entry("h3-ctrl", "h3-artc", "alpha", None);
        e2.supports = vec!["h3sup2".to_string()];
        imp(&mut store, e2, "control claim");
        store.all_revision_meta_calls.set(0);
        assert_eq!(actual_citation_decision(&store, "h3-ctrl", &alpha), Some(false), "control claim opens");
        assert_eq!(store.all_revision_meta_calls.get(), 0, "control stays targeted");
    }

    // ---- G6: linear supersession walk, differential + scaling ----

    fn meta_of(revision: &str, supersedes: Option<&str>, mode: &str, scope: &str) -> crate::store::eligibility::RevisionMeta {
        crate::store::eligibility::RevisionMeta {
            revision: revision.to_string(),
            article_id: String::new(),
            effective_from: None,
            effective_until: None,
            occurred_at: None,
            author: String::new(),
            source_type: String::new(),
            project: "alpha".to_string(),
            scope: scope.to_string(),
            authority: 0,
            supersedes: supersedes.map(str::to_string),
            supersede_mode: mode.to_string(),
            claim_key: String::new(),
            audience: String::new(),
        }
    }

    /// The independent naive reference walker: per-head, per-walk visited set,
    /// exactly the legacy O(V^2) semantics the linear walk must reproduce.
    type WalkLink = (Option<String>, String, String);

    fn naive_superseded(
        heads: &[String],
        link_of: &dyn Fn(&str) -> Option<WalkLink>,
        query_scope: &str,
    ) -> std::collections::HashSet<String> {
        let mut superseded = std::collections::HashSet::new();
        for head in heads {
            let mut author = head.clone();
            let mut visited = std::collections::HashSet::new();
            loop {
                if !visited.insert(author.clone()) {
                    break;
                }
                let Some((supersedes, mode, scope)) = link_of(&author) else { break };
                let Some(target) = supersedes else { break };
                if !crate::store::eligibility::supersedes_in_scope_parts(&mode, &scope, query_scope) {
                    break;
                }
                superseded.insert(target.clone());
                author = target;
            }
        }
        superseded
    }

    /// One shape = a link map; entries may be live revisions or tombstones.
    /// Runs both walkers over every scope and several head orderings.
    fn assert_walk_parity(
        live: &[(&str, Option<&str>, &str, &str)],
        tombstones: &[(&str, &str, &str, &str)],
        scopes: &[&str],
    ) {
        let metas: Vec<crate::store::eligibility::RevisionMeta> = live.iter()
            .map(|(r, s, m, sc)| meta_of(r, *s, m, sc))
            .collect();
        let meta_index: std::collections::HashMap<&str, &crate::store::eligibility::RevisionMeta> =
            metas.iter().map(|m| (m.revision.as_str(), m)).collect();
        let tomb_map: std::collections::HashMap<String, (String, String, String)> = tombstones.iter()
            .map(|(r, t, m, s)| (r.to_string(), (t.to_string(), m.to_string(), s.to_string())))
            .collect();
        let link_of = |rev: &str| -> Option<WalkLink> {
            if let Some(m) = meta_index.get(rev) {
                return Some((m.supersedes.clone(), m.supersede_mode.clone(), m.scope.clone()));
            }
            tomb_map.get(rev).map(|(t, m, s)| {
                (if t.is_empty() { None } else { Some(t.clone()) }, m.clone(), s.clone())
            })
        };
        let all_heads: Vec<String> = live.iter().map(|(r, _, _, _)| r.to_string()).collect();
        for scope in scopes {
            for permutation in [all_heads.clone(), {
                let mut v = all_heads.clone(); v.reverse(); v
            }, {
                let mut v = all_heads.clone(); v.rotate_left(1); v
            }] {
                let heads_meta: Vec<&crate::store::eligibility::RevisionMeta> = permutation.iter()
                    .filter_map(|r| meta_index.get(r.as_str()).copied())
                    .collect();
                let (fast, _steps) = crate::store::eligibility::compute_superseded_set(
                    heads_meta, &meta_index, &tomb_map, scope,
                );
                let naive = naive_superseded(&permutation, &link_of, scope);
                assert_eq!(
                    fast, naive,
                    "walk parity failed for scope {scope:?} order {permutation:?}: fast {fast:?} vs naive {naive:?}"
                );
            }
        }
    }

    #[test]
    fn g6_linear_walk_matches_naive_reference_on_every_graph_shape() {
        let scopes = ["", "staging", "prod"];
        // Linear chain.
        assert_walk_parity(
            &[("c1", None, "full", ""), ("c2", Some("c1"), "full", ""), ("c3", Some("c2"), "full", ""), ("c4", Some("c3"), "full", "")],
            &[], &scopes,
        );
        // Branching reverse tree: two correctors of one root, each corrected.
        assert_walk_parity(
            &[
                ("b1", None, "full", ""),
                ("b2", Some("b1"), "full", ""),
                ("b3", Some("b1"), "full", ""),
                ("b4", Some("b2"), "full", ""),
                ("b5", Some("b3"), "full", ""),
            ],
            &[], &scopes,
        );
        // Partial-scoped intermediate: r1(broad) <- r2(partial, staging) <- r3(full, staging).
        assert_walk_parity(
            &[
                ("r1", None, "full", ""),
                ("r2", Some("r1"), "partial", "staging"),
                ("r3", Some("r2"), "full", "staging"),
            ],
            &[], &scopes,
        );
        // Revoked intermediates still propagate linkage — the pure walk
        // treats them as ordinary live links (revocation filters heads and
        // superseding visibility, never the linkage itself), so this shape
        // is covered by the chain cases. Deletion tombstone intermediate:
        // the link across the purge gap lives only in tombstones.
        assert_walk_parity(
            &[("t1", None, "full", ""), ("t3", Some("t2"), "full", "")],
            &[("t2", "t1", "full", "")],
            &scopes,
        );
        // Self-loop.
        assert_walk_parity(&[("s1", Some("s1"), "full", "")], &[], &scopes);
        // 2-cycle.
        assert_walk_parity(
            &[("x1", Some("x2"), "full", ""), ("x2", Some("x1"), "full", "")],
            &[], &scopes,
        );
        // Lasso: tail into a cycle.
        assert_walk_parity(
            &[
                ("l1", Some("l2"), "full", ""),
                ("l2", Some("l3"), "full", ""),
                ("l3", Some("l2"), "full", ""),
            ],
            &[], &scopes,
        );
        // Branch into a shared cycle from two tails.
        assert_walk_parity(
            &[
                ("y1", Some("y3"), "full", ""),
                ("y2", Some("y3"), "full", ""),
                ("y3", Some("y4"), "full", ""),
                ("y4", Some("y3"), "full", ""),
            ],
            &[], &scopes,
        );
    }

    #[test]
    fn g6_thousand_node_chain_walks_in_linear_steps() {
        let n = 1000usize;
        let metas: Vec<crate::store::eligibility::RevisionMeta> = (0..n)
            .map(|i| {
                let rev = format!("n{i}");
                let sup = if i == 0 { None } else { Some(format!("n{}", i - 1)) };
                meta_of(&rev, sup.as_deref(), "full", "")
            })
            .collect();
        let meta_index: std::collections::HashMap<&str, &crate::store::eligibility::RevisionMeta> =
            metas.iter().map(|m| (m.revision.as_str(), m)).collect();
        let tomb = std::collections::HashMap::new();
        let (superseded, steps) = crate::store::eligibility::compute_superseded_set(
            metas.iter(), &meta_index, &tomb, "",
        );
        assert_eq!(superseded.len(), n - 1, "every node but the chain head is superseded");
        assert!(!superseded.contains(&format!("n{}", n - 1)), "the live head survives");
        assert!(superseded.contains("n0") && superseded.contains(&format!("n{}", n - 2)));
        assert!(
            steps <= 2 * n,
            "walk steps {steps} exceed the linear bound 2N = {} — the quadratic per-head re-expansion is back",
            2 * n
        );
    }

    #[test]
    fn supersession_parents_and_ancestors_never_scan_whole_store() {
        let mut store = mem_store();
        imp(&mut store, entry("pa-1", "pa-art", "alpha", None), "parents base");
        imp(&mut store, entry("pa-2", "pa-art", "alpha", Some("pa-1")), "parents correction");
        imp(&mut store, entry("pa-3", "pa-art", "alpha", Some("pa-2")), "parents head");
        // Live-over-tombstone precedence: a revision row and a tombstone row
        // with the same id disagree — the live row must win.
        store.conn.execute(
            "INSERT INTO revision_tombstones (revision, supersedes, supersede_mode, scope, deleted_at) VALUES ('pa-3', 'pa-1', 'full', '', '2026-01-02')",
            [],
        ).expect("conflicting tombstone");
        store.all_revision_meta_calls.set(0);
        let parents = crate::store::eligibility::load_supersession_parents(&store).expect("parents");
        assert_eq!(store.all_revision_meta_calls.get(), 0, "load_supersession_parents must not scan whole-store metadata");
        assert_eq!(parents.get("pa-2").map(String::as_str), Some("pa-1"));
        assert_eq!(parents.get("pa-3").map(String::as_str), Some("pa-2"), "live linkage wins over the conflicting tombstone");
        // Empty ancestor resolution never touches SQLite metadata at all.
        store.all_revision_meta_calls.set(0);
        let empty = crate::store::chain_ancestors_for(&store, std::iter::empty::<&str>()).expect("empty ancestors");
        assert!(empty.is_empty());
        assert_eq!(store.all_revision_meta_calls.get(), 0, "empty ancestor resolution must not scan");
        // Non-empty resolution remains exact through the targeted loader.
        store.all_revision_meta_calls.set(0);
        let anc = crate::store::chain_ancestors_for(&store, ["pa-3"]).expect("ancestors");
        assert_eq!(store.all_revision_meta_calls.get(), 0, "targeted ancestor resolution must not scan whole-store metadata");
        let set = anc.get("pa-3").expect("pa-3 entry");
        assert!(set.contains("pa-2") && set.contains("pa-1"), "full transitive ancestry, got {set:?}");
    }

    // ---- H1: three-way startup integrity ----

    fn three_way_sets(store: &Store) -> (Vec<String>, Vec<String>, Vec<String>) {
        let ids = |sql: &str| -> Vec<String> {
            let mut stmt = store.conn.prepare(sql).unwrap();
            let mut v: Vec<String> = stmt.query_map([], |r| r.get(0)).unwrap().flatten().collect();
            v.sort();
            v
        };
        (
            ids("SELECT id FROM passages"),
            ids("SELECT passage_id FROM passages_fts"),
            ids("SELECT passage_id FROM passage_fts_map"),
        )
    }

    #[test]
    fn h1_duplicate_fts_rows_rebuild_canonically_on_open() {
        // Repro A: passages_fts holds (A, A) — count-matching but missing B
        // with a duplicated A — and the map is corrupted alongside.
        let path = std::env::temp_dir().join(format!("mem-h1a-{}-{}.db", std::process::id(), uuid_simple()));
        let _ = std::fs::remove_file(&path);
        {
            let mut store = Store::open(&path).expect("open");
            imp(&mut store, entry("h1a-ra", "h1a-art", "public", None), "alpha beacon passage text");
            imp(&mut store, entry("h1a-rb", "h1a-art2", "public", None), "bravo beacon passage text");
            store.rebuild_index().expect("rebuild");
            // Corrupt: drop B's FTS row, duplicate A's, scramble the map.
            store.conn.execute("DELETE FROM passages_fts WHERE passage_id LIKE 'h1a-rb%'", []).unwrap();
            let a_row: (String, String) = store.conn.query_row(
                "SELECT passage_id, index_text FROM passages_fts WHERE passage_id LIKE 'h1a-ra%'",
                [], |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap();
            store.conn.execute(
                "INSERT INTO passages_fts (passage_id, index_text) VALUES (?1, ?2)",
                params![a_row.0, a_row.1],
            ).unwrap();
            store.conn.execute_batch("DELETE FROM passage_fts_map").unwrap();
        }
        let store = Store::open(&path).expect("reopen must repair duplicate FTS rows");
        let (p, f, m) = three_way_sets(&store);
        assert_eq!(p, f, "FTS set equals canonical passages after repair");
        assert_eq!(p, m, "map set equals canonical passages after repair");
        assert!(p.iter().any(|id| id.starts_with("h1a-ra")) && p.iter().any(|id| id.starts_with("h1a-rb")), "both A and B present");
        // Delete A: zero indexed trace of A survives anywhere; B intact.
        crate::store::delete_revision(&store, "h1a-ra").expect("delete A");
        let fts_after = fts_pairs(&store);
        assert!(!fts_after.iter().any(|(pid, _)| pid.starts_with("h1a-ra")), "zero FTS rows for A");
        assert!(map_pairs(&store).iter().all(|(pid, _)| !pid.starts_with("h1a-ra")), "zero map rows for A");
        let terms: i64 = store.conn.query_row(
            "SELECT COUNT(*) FROM passages_fts WHERE passages_fts MATCH 'alpha*'", [], |r| r.get(0),
        ).unwrap();
        assert_eq!(terms, 0, "zero indexed terms for A remain");
        assert!(fts_after.iter().any(|(pid, _)| pid.starts_with("h1a-rb")), "B intact in FTS");
        let cfg = crate::search::RetrievalConfig::default();
        let out = crate::search::search(&store, "bravo beacon", "public", &cfg).expect("search");
        assert_eq!(out.status, "ok");
        assert!(out.passages.iter().any(|pp| pp.text.contains("bravo beacon passage text")), "B searchable");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn h1_damaged_upgrade_equal_counts_rebuilds_from_canonical() {
        // Repro B: the draft-889d043 damage shape — canonical passages = {C}
        // only, while passages_fts and passage_fts_map = {B} only, with EQUAL
        // counts (1/1/1) defeating any count-only integrity check.
        let path = std::env::temp_dir().join(format!("mem-h1b-{}-{}.db", std::process::id(), uuid_simple()));
        let _ = std::fs::remove_file(&path);
        {
            let mut store = Store::open(&path).expect("open");
            imp(&mut store, entry("h1b-ra", "h1b-art", "public", None), "alpha beacon passage text");
            imp(&mut store, entry("h1b-rb", "h1b-art2", "public", None), "bravo beacon passage text");
            imp(&mut store, entry("h1b-rc", "h1b-art3", "public", None), "charlie beacon passage text");
            store.rebuild_index().expect("rebuild");
            crate::store::delete_revision(&store, "h1b-ra").expect("delete A");
            // Simulate the damage: canonical passages keep ONLY C; the index
            // side keeps ONLY B. Equal cardinalities 1/1/1.
            store.conn.execute_batch(
                "DELETE FROM citations WHERE passage_id IN (SELECT id FROM passages WHERE revision != 'h1b-rc');
                 DELETE FROM embeddings WHERE passage_id IN (SELECT id FROM passages WHERE revision != 'h1b-rc');
                 DELETE FROM passages WHERE revision != 'h1b-rc';
                 DELETE FROM passages_fts WHERE passage_id NOT LIKE 'h1b-rb%';
                 DELETE FROM passage_fts_map WHERE passage_id NOT LIKE 'h1b-rb%';
                 DELETE FROM passages_fts WHERE passage_id LIKE 'h1b-rc%';
                 DELETE FROM passage_fts_map WHERE passage_id LIKE 'h1b-rc%';"
            ).unwrap();
            let counts: (i64, i64, i64) = (
                store.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0)).unwrap(),
                store.conn.query_row("SELECT COUNT(*) FROM passages_fts", [], |r| r.get(0)).unwrap(),
                store.conn.query_row("SELECT COUNT(*) FROM passage_fts_map", [], |r| r.get(0)).unwrap(),
            );
            assert_eq!(counts, (1, 1, 1), "damage fixture: equal counts, divergent sets");
        }
        let store = Store::open(&path).expect("reopen must repair the damaged upgrade state");
        let (p, f, m) = three_way_sets(&store);
        assert_eq!(p.len(), 1, "exactly one canonical passage");
        assert!(p[0].starts_with("h1b-rc"), "canonical is C");
        assert_eq!(p, f, "FTS rebuilt to exactly canonical C");
        assert_eq!(p, m, "map rebuilt to exactly canonical C");
        // C searchable; B abstains.
        let cfg = crate::search::RetrievalConfig::default();
        let out = crate::search::search(&store, "charlie beacon", "public", &cfg).expect("search C");
        assert_eq!(out.status, "ok", "C searchable after repair");
        assert!(out.passages.iter().any(|pp| pp.text.contains("charlie beacon passage text")));
        let out_b = crate::search::search(&store, "bravo beacon", "public", &cfg).expect("search B");
        assert!(out_b.status != "ok" || out_b.passages.iter().all(|pp| !pp.text.contains("bravo beacon passage text")),
            "B abstains — completely gone from the index");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn h1_healthy_pre_f5_store_repairs_map_only_keeping_docids() {
        // Tier-1 control: a pre-F5 store (canonical passages == FTS, map
        // empty) must repair map-only WITHOUT rebuilding the FTS table —
        // docids unchanged.
        let path = std::env::temp_dir().join(format!("mem-h1c-{}-{}.db", std::process::id(), uuid_simple()));
        let _ = std::fs::remove_file(&path);
        let pre_docids: Vec<(String, i64)>;
        {
            let mut store = Store::open(&path).expect("open");
            imp(&mut store, entry("h1c-ra", "h1c-art", "public", None), "alpha beacon passage text");
            imp(&mut store, entry("h1c-rb", "h1c-art2", "public", None), "bravo beacon passage text");
            store.rebuild_index().expect("rebuild");
            pre_docids = fts_pairs(&store);
            // Simulate the pre-F5 state: drop the map entirely.
            store.conn.execute_batch("DELETE FROM passage_fts_map").unwrap();
        }
        let store = Store::open(&path).expect("reopen repairs map-only");
        assert_eq!(fts_pairs(&store), pre_docids, "FTS docids byte-identical — Tier 1 never touched the FTS table");
        assert_eq!(map_pairs(&store), pre_docids, "map backfilled to the exact docid bijection");
        let _ = std::fs::remove_file(&path);
    }
}


// ---- generation-keyed dense cache invalidation (issue #228) ----------------
#[cfg(test)]
mod dense_cache_tests {
    use crate::store::Store;

    fn mem_store() -> Store {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("mem-dcachetest-{}-{nanos}.db", std::process::id()));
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
        let path = std::env::temp_dir().join(format!("mem-dcext-{}-{nanos}.db", std::process::id()));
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

/// Pre-v1 schema rejection: a store missing the v1 `group_size` column is
/// rejected fail-closed at open — pre-launch dev stores are never silently
/// reshaped by in-place migrations.
#[test]
fn pre_v1_fact_support_groups_fails_closed_at_open() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("mig.db");
    let store = crate::store::Store::open(&db).unwrap();
    store.conn.execute("ALTER TABLE fact_support_groups DROP COLUMN group_size", []).unwrap();
    drop(store);
    let err = match crate::store::Store::open(&db) {
        Ok(_) => panic!("pre-v1 shape must be rejected"),
        Err(e) => e,
    };
    assert!(matches!(err, crate::store::StoreError::SchemaMismatch { .. }), "wrong error: {err:?}");
}
