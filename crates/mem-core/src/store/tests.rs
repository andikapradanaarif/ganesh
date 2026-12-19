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
        // The exact production candidate-hydration join shape (F5): passage ->
        // mapping table -> FTS docid. FTS5 renders xBestIndex constraint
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
                   WHERE p.id = 'eqp-r1#p1'";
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
        crate::store::eligibility::ALL_REVISION_META_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
        let decision = actual_citation_decision(&store, "f9-cited", &["alpha".to_string()]);
        assert_eq!(decision, Some(false), "plain cited revision opens unmarked");
        let scans = crate::store::eligibility::ALL_REVISION_META_CALLS.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(scans, 0, "citation open must not perform a single whole-store metadata scan, got {scans}");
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
